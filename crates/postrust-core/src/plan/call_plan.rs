//! RPC (stored function) call planning.

use crate::api_request::{ApiRequest, Payload, QualifiedIdentifier};
use crate::error::{Error, Result};
use crate::schema_cache::Routine;
use serde::{Deserialize, Serialize};

/// A plan for calling a stored function.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallPlan {
    /// Function identifier
    pub function: QualifiedIdentifier,
    /// Call parameters
    pub params: CallParams,
    /// Whether to return a scalar result
    pub returns_scalar: bool,
    /// The declared return type, as PostgreSQL spells it.
    ///
    /// Used to decide whether this process can decode the result or whether
    /// the database should render it, exactly as for a table's columns.
    #[serde(default)]
    pub return_type: Option<String>,
    /// Whether the function is set-returning
    pub returns_set: bool,
    /// Whether the function returns nothing at all.
    ///
    /// A `void` function has no result to report, which is 204 rather than a
    /// body of `null` -- and `RetType::Void` has no type name, so asking for
    /// one would never find it.
    #[serde(default)]
    pub returns_void: bool,
    /// Whether the return type is composite (row type or `record`): its
    /// columns are real output columns, never the function-name wrapper.
    #[serde(default)]
    pub returns_composite: bool,
    /// Function volatility (for transaction handling)
    pub volatility: String,
    /// Declared parameter types, in the routine's own order, as
    /// `(name, pg_type)`.
    ///
    /// Arguments arrive from the URL or a JSON body as strings. Binding them
    /// as `text` leaves PostgreSQL unable to resolve any signature that isn't
    /// text -- `add_them(a => text, b => text) does not exist` -- so each one
    /// is cast to its declared type at call time.
    ///
    /// The type is the one an argument can be cast to without losing part of
    /// itself: a `char(4)` parameter is stored as bare `character`, whose
    /// length is one, and a parameter's length is not enforced anyway.
    #[serde(default)]
    pub param_types: Vec<(String, String)>,
    /// The media type the function's value already is, where its return type
    /// is a domain that says so.
    ///
    /// The result is that media type rather than something to serialise as
    /// JSON, so it is returned verbatim -- but only where the client asked for
    /// it, since a function whose value is a PNG is still a value a client may
    /// want as JSON.
    #[serde(default)]
    pub media_type: Option<String>,
    /// The type that domain is a domain over -- what says whether the value
    /// is bytes or text.
    #[serde(default)]
    pub media_base_type: Option<String>,
    /// The columns the result has, where the function declares its own.
    ///
    /// `RETURNS TABLE(a text, b colour)` has no table to read the result's
    /// shape from, so `SELECT *` is all that can be asked for -- and a column
    /// of a type this process cannot decode comes back null. Knowing the
    /// columns is what lets the database render those instead.
    #[serde(default)]
    pub output_columns: Vec<(String, String)>,
    /// The names of the parameters declared `VARIADIC`.
    ///
    /// Named notation spells one `VARIADIC v := ...`; `v => ...` finds no
    /// function at all, because the array is the whole of the variadic tail
    /// rather than one value of it.
    #[serde(default)]
    pub variadic_params: Vec<String>,
}

/// How parameters are passed to the function.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CallParams {
    /// Named parameters from URL query or JSON body
    Named(Vec<(String, Option<String>)>),
    /// Positional parameters (from JSON array)
    Positional(Vec<Option<String>>),
    /// Single JSON object passed as first argument
    SingleObject(bytes::Bytes),
    /// The whole request body, as the one parameter the function does not name.
    ///
    /// `unnamed_json_param(json)` declares a parameter with no name, so no
    /// argument can be addressed to it; what it takes is the body itself,
    /// cast to the type it declares. An absent body is that parameter's
    /// `NULL`, not a call with no arguments -- the function has one either
    /// way.
    SingleUnnamed {
        /// The raw body, absent when the request had none.
        body: Option<bytes::Bytes>,
        /// The type the parameter declares, which the body is cast to.
        pg_type: String,
    },
    /// No parameters
    None,
}

impl CallPlan {
    /// Create a call plan from an API request.
    pub fn from_request(request: &ApiRequest, routine: &Routine) -> Result<Self> {
        // PostgREST Plan.hs failMaxAffectedRpcReturnsSingle: counting affected
        // rows needs a set to count.
        if request.preferences.max_affected.is_some()
            && request.preferences.handling == crate::api_request::PreferHandling::Strict
            && !routine.return_type.is_set_returning()
        {
            return Err(crate::error::Error::MaxAffectedRpcViolation);
        }

        let qi = routine.qualified_identifier();

        let params = extract_call_params(request, routine)?;

        let returns_scalar = !routine.return_type.is_set_returning()
            && routine
                .return_type
                .type_name()
                .map(|t| !t.contains("record"))
                .unwrap_or(true);

        Ok(Self {
            function: qi,
            params,
            returns_scalar,
            return_type: routine.return_type.type_name().map(str::to_string),
            returns_set: routine.return_type.is_set_returning(),
            returns_void: matches!(routine.return_type, crate::schema_cache::RetType::Void),
            returns_composite: routine.returns_composite,
            volatility: format!("{:?}", routine.volatility),
            param_types: routine
                .params
                .iter()
                .map(|p| (p.name.clone(), p.type_max_length.clone()))
                .collect(),
            media_type: routine.media_type.clone(),
            media_base_type: routine.media_base_type.clone(),
            output_columns: routine.output_columns.clone(),
            variadic_params: routine
                .params
                .iter()
                .filter(|p| p.variadic)
                .map(|p| p.name.clone())
                .collect(),
        })
    }

    /// Check if this call has parameters.
    pub fn has_params(&self) -> bool {
        !matches!(self.params, CallParams::None)
    }
}

/// Extract call parameters from request.
fn extract_call_params(request: &ApiRequest, routine: &Routine) -> Result<CallParams> {
    // A parameter with no name cannot be given an argument by name. What such
    // a function takes is the body itself, whatever the body says.
    if let [param] = routine.params.as_slice() {
        if param.name.is_empty() {
            let body = match &request.payload {
                Some(Payload::ProcessedJson { raw, .. })
                | Some(Payload::RawJson(raw))
                | Some(Payload::RawPayload(raw)) => Some(raw.clone()),
                Some(Payload::ProcessedUrlEncoded { .. }) | None => None,
            };
            return Ok(CallParams::SingleUnnamed {
                body,
                pg_type: param.param_type.clone(),
            });
        }
    }

    // Check for JSON body first
    if let Some(payload) = &request.payload {
        match payload {
            Payload::ProcessedJson { raw, .. } => {
                // Check if it's an object or array
                let value: serde_json::Value =
                    serde_json::from_slice(raw).map_err(|e| Error::InvalidBody(e.to_string()))?;

                // A call takes one set of arguments. A body written as an
                // array offers several, and PostgREST reads the first --
                // `LIMIT 1` over the record set it makes of the body.
                let value = match value {
                    serde_json::Value::Array(rows)
                        if rows.first().is_some_and(serde_json::Value::is_object) =>
                    {
                        rows.into_iter().next().unwrap_or(serde_json::Value::Null)
                    }
                    other => other,
                };

                match value {
                    serde_json::Value::Object(map) => {
                        // `?columns=` names which of the body's keys are
                        // arguments, and a key the function does not declare
                        // is not one -- the body may carry more than the call
                        // needs.
                        let map: serde_json::Map<String, serde_json::Value> = map
                            .into_iter()
                            .filter(|(name, _)| {
                                request
                                    .query_params
                                    .columns
                                    .as_ref()
                                    .map(|columns| columns.contains(name))
                                    .unwrap_or(true)
                                    && routine.params.iter().any(|p| &p.name == name)
                            })
                            .collect();

                        // Named parameters from JSON object
                        let params: Vec<(String, Option<String>)> = map
                            .into_iter()
                            .map(|(k, v)| {
                                // A `json` parameter takes the body's value as
                                // the body wrote it: a JSON string is a JSON
                                // string, and unquoting it first turns
                                // `"{\"key\": 3}"` into an object the caller
                                // did not pass -- or, for `"text"`, into
                                // something that is not JSON at all.
                                let takes_json = routine.params.iter().any(|p| {
                                    p.name == k && matches!(p.param_type.as_str(), "json" | "jsonb")
                                });
                                // JSON null is SQL NULL, not the empty string:
                                // a UUID or timestamp parameter cannot parse
                                // `''`, and PostgREST passes null through.
                                if v.is_null() {
                                    return (k, None);
                                }
                                // Extract string values without JSON quotes
                                let value = match v {
                                    ref value if takes_json => value.to_string(),
                                    serde_json::Value::String(s) => s,
                                    // A JSON array for a parameter the function
                                    // declares as an array is that array, not a
                                    // string spelled in JSON: `{"v":["a","b"]}`
                                    // passes two values to a variadic. PostgreSQL
                                    // reads `{...}`, not `[...]`.
                                    serde_json::Value::Array(items)
                                        if routine.params.iter().any(|p| {
                                            p.name == k && p.param_type.ends_with("[]")
                                        }) =>
                                    {
                                        array_literal(
                                            &items
                                                .iter()
                                                .map(|item| match item {
                                                    serde_json::Value::String(s) => s.clone(),
                                                    other => other.to_string(),
                                                })
                                                .collect::<Vec<_>>(),
                                        )
                                    }
                                    other => other.to_string(),
                                };
                                (k, Some(value))
                            })
                            .collect();
                        return Ok(CallParams::Named(params));
                    }
                    serde_json::Value::Array(_) => {
                        // Pass entire JSON as single argument
                        return Ok(CallParams::SingleObject(raw.clone()));
                    }
                    _ => {
                        // Scalar value - pass as single argument
                        return Ok(CallParams::SingleObject(raw.clone()));
                    }
                }
            }
            Payload::ProcessedUrlEncoded { data, .. } => {
                // A form body is named arguments like any other, repeats and
                // all: the same name twice is one variadic argument or the
                // last of them, never two arguments.
                return Ok(named_arguments(
                    data.iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                    routine,
                ));
            }
            Payload::RawJson(raw) | Payload::RawPayload(raw) => {
                return Ok(CallParams::SingleObject(raw.clone()));
            }
        }
    }

    // Fall back to query parameters. Only those naming a declared parameter
    // are arguments -- the rest are filters on the function's result, which
    // is how `/rpc/getallprojects?id=eq.1` filters rather than failing.
    if !request.query_params.params.is_empty() {
        let mut args: Vec<(String, Vec<String>)> = Vec::new();
        for (name, value) in &request.query_params.params {
            // A value carrying an operator filters the result; only a bare
            // one is an argument. `?id=5&id=gt.2` is both at once.
            if crate::api_request::value_is_filter(value) {
                continue;
            }
            if !routine.params.iter().any(|p| &p.name == name) {
                continue;
            }
            match args.iter_mut().find(|(existing, _)| existing == name) {
                Some((_, values)) => values.push(value.clone()),
                None => args.push((name.clone(), vec![value.clone()])),
            }
        }

        // A name given more than once is one argument, not two: for a
        // variadic parameter every value goes into the array it takes, and
        // for any other the last one wins -- repeating it cannot mean asking
        // for two values where the signature has room for one.
        let args: Vec<(String, Option<String>)> = args
            .into_iter()
            .map(|(name, values)| {
                let variadic = routine.params.iter().any(|p| p.name == name && p.variadic);
                let value = match variadic {
                    true => array_literal(&values),
                    false => values.last().cloned().unwrap_or_default(),
                };
                (name, Some(value))
            })
            .collect();

        if !args.is_empty() {
            return Ok(CallParams::Named(args));
        }
    }

    // No parameters
    Ok(CallParams::None)
}

/// Group named arguments, collapsing repeats the way a call must.
///
/// A name given more than once is one argument, not two: for a variadic
/// parameter every value goes into the array it takes, and for any other the
/// last one wins -- repeating it cannot mean asking for two values where the
/// signature has room for one. Names the function does not declare are left
/// out; the body may carry more than the call needs.
fn named_arguments(
    supplied: impl IntoIterator<Item = (String, String)>,
    routine: &Routine,
) -> CallParams {
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for (name, value) in supplied {
        if !routine.params.iter().any(|p| p.name == name) {
            continue;
        }
        match grouped.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, values)) => values.push(value),
            None => grouped.push((name, vec![value])),
        }
    }

    let args: Vec<(String, Option<String>)> = grouped
        .into_iter()
        .map(|(name, values)| {
            let variadic = routine.params.iter().any(|p| p.name == name && p.variadic);
            let value = match variadic {
                true => array_literal(&values),
                false => values.last().cloned().unwrap_or_default(),
            };
            (name, Some(value))
        })
        .collect();

    match args.is_empty() {
        true => CallParams::None,
        false => CallParams::Named(args),
    }
}

/// Render values as a PostgreSQL array literal.
///
/// Every element is quoted, which is always valid and saves deciding which
/// ones would otherwise need it -- an element containing a comma, a brace or a
/// quote of its own would silently change the array's shape.
fn array_literal(values: &[String]) -> String {
    let elements: Vec<String> = values
        .iter()
        .map(|value| format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", elements.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_cache::{FuncVolatility, RetType};

    fn make_routine() -> Routine {
        Routine {
            output_columns: Vec::new(),
            media_type: None,
            media_base_type: None,
            schema: "public".into(),
            name: "get_users".into(),
            description: None,
            params: vec![],
            return_type: RetType::SetOf("users".into()),
            returns_composite: true,
            volatility: FuncVolatility::Stable,
            has_variadic: false,
            isolation_level: None,
            settings: vec![],
            is_procedure: false,
        }
    }

    #[test]
    fn test_call_plan_basic() {
        let request = ApiRequest::default();
        let routine = make_routine();

        let plan = CallPlan::from_request(&request, &routine).unwrap();

        assert_eq!(plan.function.name, "get_users");
        assert!(plan.returns_set);
        assert!(!plan.returns_scalar);
        assert!(plan.returns_composite);
    }

    #[test]
    fn test_call_plan_scalar_is_not_composite() {
        let request = ApiRequest::default();
        let routine = Routine {
            return_type: RetType::Single("integer".into()),
            returns_composite: false,
            ..make_routine()
        };

        let plan = CallPlan::from_request(&request, &routine).unwrap();

        assert!(plan.returns_scalar);
        assert!(!plan.returns_set);
        assert!(!plan.returns_composite);
    }

    #[test]
    fn test_json_null_rpc_argument_stays_null() {
        let body = bytes::Bytes::from_static(br#"{"p_uuid":null,"p_ts":null}"#);
        let request = ApiRequest {
            payload: Some(Payload::ProcessedJson {
                raw: body,
                keys: ["p_uuid", "p_ts"].into_iter().map(str::to_string).collect(),
            }),
            ..Default::default()
        };
        let routine = Routine {
            params: vec![
                crate::schema_cache::RoutineParam {
                    name: "p_uuid".into(),
                    param_type: "uuid".into(),
                    type_max_length: "uuid".into(),
                    required: true,
                    variadic: false,
                    session: false,
                },
                crate::schema_cache::RoutineParam {
                    name: "p_ts".into(),
                    param_type: "timestamp with time zone".into(),
                    type_max_length: "timestamp with time zone".into(),
                    required: true,
                    variadic: false,
                    session: false,
                },
            ],
            ..make_routine()
        };

        let plan = CallPlan::from_request(&request, &routine).unwrap();
        match &plan.params {
            CallParams::Named(params) => {
                // Named, so their order means nothing -- and it is the
                // body's under `compat-key-order`, sorted without it.
                let mut params = params.clone();
                params.sort();
                assert_eq!(
                    params,
                    vec![("p_ts".to_string(), None), ("p_uuid".to_string(), None)]
                );
            }
            other => panic!("expected named null parameters, got {other:?}"),
        }

        let fragment = crate::query::QueryBuilder::build_call(&plan, None).unwrap();
        let sql = fragment.sql();
        // Each is cast to its own type, whichever placeholder it is given.
        assert!(sql.contains("::timestamp with time zone"), "got {sql}");
        assert!(sql.contains("::uuid"), "got {sql}");
        assert!(sql.contains("$1::") && sql.contains("$2::"), "got {sql}");
        assert!(fragment.params().iter().all(|p| p.is_null()));
        assert!(!sql.contains("''"), "got {sql}");
    }

    #[test]
    fn test_call_params_none() {
        let request = ApiRequest::default();
        let routine = make_routine();

        let plan = CallPlan::from_request(&request, &routine).unwrap();
        assert!(!plan.has_params());
    }
}
