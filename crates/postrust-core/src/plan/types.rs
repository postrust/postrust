//! Coercible types for query planning.
//!
//! These types carry additional type information needed for
//! proper SQL generation with type coercion.

use crate::api_request::{
    AggregateFunction, Field, Filter, JoinType, JsonPath, LogicOperator, LogicTree, OpExpr,
    OrderDirection, OrderNulls, OrderTerm, QualifiedIdentifier,
};
use serde::{Deserialize, Serialize};

/// A field with type coercion information.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoercibleField {
    /// Field name
    pub name: String,
    /// JSON path (for JSON columns)
    pub json_path: JsonPath,
    /// Whether to convert to JSON
    pub to_json: bool,
    /// Full-text search configuration
    pub to_tsvector: Option<String>,
    /// PostgreSQL type
    pub ir_type: String,
    /// Base type (for domains)
    pub base_type: String,
    /// Type transformer function
    pub transform: Option<String>,
    /// Default value expression
    pub default: Option<String>,
    /// Whether to select full row
    pub full_row: bool,
    /// A function to read this field from, rather than a column of the table.
    ///
    /// Carries the relation to pass it as well as the function itself: the
    /// call is `always_true(items)`, and the name of the row is only known
    /// where the plan was built.
    #[serde(default)]
    pub computed: Option<ComputedRef>,
}

/// A computed field: a function applied to the row.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ComputedRef {
    /// The function to call.
    pub function: QualifiedIdentifier,
    /// The relation whose row it takes, as it is named in the query.
    pub relation: String,
    /// The type that row is, which is not always what the query can infer.
    ///
    /// A mutation reads its rows back out of a CTE, and a CTE's row is a
    /// `record`: `computed_overload(record) is not unique` is PostgreSQL
    /// declining to choose between the overload on `items` and the one on
    /// `items2`, because nothing said which it had. Casting the row to the
    /// relation's own type says so, and is a no-op everywhere it was already
    /// unambiguous.
    pub row_type: QualifiedIdentifier,
}

/// Whether a JSON path over a column of `pg_type` has to go through `to_jsonb`.
///
/// `->` and `->>` are only defined on `json` and `jsonb`. PostgREST lets them
/// reach into anything the database can render as JSON -- a composite type, an
/// array -- by converting the column first, so `numbers->0` indexes an
/// `integer[]` and `num->i` reads a field of a composite. A column that is
/// already JSON is left alone: converting it would be a no-op at best and, for
/// `json`, a needless re-parse.
fn needs_to_json(json_path: &JsonPath, pg_type: &str) -> bool {
    !json_path.is_empty() && !matches!(pg_type, "json" | "jsonb")
}

impl CoercibleField {
    /// Create from a simple field name.
    pub fn simple(name: impl Into<String>, pg_type: impl Into<String>) -> Self {
        let type_str = pg_type.into();
        Self {
            name: name.into(),
            json_path: vec![],
            to_json: false,
            to_tsvector: None,
            ir_type: type_str.clone(),
            base_type: type_str,
            transform: None,
            default: None,
            full_row: false,
            computed: None,
        }
    }

    /// Create from an API field with type info.
    pub fn from_field(field: &Field, pg_type: &str) -> Self {
        Self {
            name: field.name.clone(),
            json_path: field.json_path.clone(),
            to_json: needs_to_json(&field.json_path, pg_type),
            to_tsvector: None,
            ir_type: pg_type.to_string(),
            base_type: pg_type.to_string(),
            transform: None,
            default: None,
            full_row: false,
            computed: None,
        }
    }
}

/// A select field with coercion and aggregation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoercibleSelectField {
    /// The field
    pub field: CoercibleField,
    /// Aggregate function
    pub aggregate: Option<AggregateFunction>,
    /// Cast for aggregate result
    pub aggregate_cast: Option<String>,
    /// Output cast
    pub cast: Option<String>,
    /// Output alias
    pub alias: Option<String>,
    /// Whether it is selected in its own type, also where that is one this
    /// process cannot decode. A query around this one writes it out.
    #[serde(default)]
    pub native: bool,
    /// Whether it is there for the query around this one to order by, and is
    /// left as it is: a value does not sort as its JSON does.
    #[serde(default)]
    pub carries_order: bool,
}

impl CoercibleSelectField {
    /// Create a simple select field.
    pub fn simple(name: &str, pg_type: &str) -> Self {
        Self {
            field: CoercibleField::simple(name, pg_type),
            aggregate: None,
            aggregate_cast: None,
            cast: None,
            alias: None,
            native: false,
            carries_order: false,
        }
    }

    /// Create with alias.
    pub fn with_alias(name: &str, pg_type: &str, alias: &str) -> Self {
        Self {
            field: CoercibleField::simple(name, pg_type),
            aggregate: None,
            aggregate_cast: None,
            cast: None,
            alias: Some(alias.to_string()),
            native: false,
            carries_order: false,
        }
    }
}

/// A filter with coercion information.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoercibleFilter {
    /// The field
    pub field: CoercibleField,
    /// The operation
    pub op_expr: OpExpr,
}

impl CoercibleFilter {
    /// Create from a filter with type info.
    pub fn from_filter(filter: &Filter, pg_type: &str) -> Self {
        Self {
            field: CoercibleField::from_field(&filter.field, pg_type),
            op_expr: filter.op_expr.clone(),
        }
    }
}

/// A logic tree with coercion information.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CoercibleLogicTree {
    /// Boolean expression
    Expr {
        /// Whether the whole node is negated (`not.and(...)`).
        negated: bool,
        /// How the children combine.
        op: LogicOperator,
        /// The operands.
        children: Vec<CoercibleLogicTree>,
    },
    /// Leaf filter
    Stmt(CoercibleFilter),
    /// NULL check for embedding
    NullEmbed {
        /// Whether the test is inverted: the embed must *not* be null.
        negated: bool,
        /// The embedded field being tested.
        field_name: String,
    },
}

impl CoercibleLogicTree {
    /// Create from a logic tree with a type resolver.
    pub fn from_logic_tree<F>(tree: &LogicTree, resolver: F) -> Self
    where
        F: Fn(&str) -> String + Copy,
    {
        match tree {
            LogicTree::Expr {
                negated,
                op,
                children,
            } => Self::Expr {
                negated: *negated,
                op: op.clone(),
                children: children
                    .iter()
                    .map(|c| Self::from_logic_tree(c, resolver))
                    .collect(),
            },
            LogicTree::Stmt(filter) => {
                let pg_type = resolver(&filter.field.name);
                Self::Stmt(CoercibleFilter::from_filter(filter, &pg_type))
            }
        }
    }
}

/// An ORDER BY term with coercion.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoercibleOrderTerm {
    /// The field
    pub field: CoercibleField,
    /// Sort direction
    pub direction: Option<OrderDirection>,
    /// NULL ordering
    pub nulls: Option<OrderNulls>,
    /// Relation (for embedded ordering)
    pub relation: Option<String>,
}

impl CoercibleOrderTerm {
    /// Create from an order term with type info.
    pub fn from_order_term(term: &OrderTerm, pg_type: &str) -> Self {
        match term {
            OrderTerm::Field {
                field,
                direction,
                nulls,
            } => Self {
                field: CoercibleField::from_field(field, pg_type),
                direction: direction.clone(),
                nulls: nulls.clone(),
                relation: None,
            },
            OrderTerm::Relation {
                relation,
                field,
                direction,
                nulls,
            } => Self {
                field: CoercibleField::from_field(field, pg_type),
                direction: direction.clone(),
                nulls: nulls.clone(),
                relation: Some(relation.clone()),
            },
        }
    }
}

/// Join condition between tables.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinCondition {
    /// Left side (table.column)
    pub left: (QualifiedIdentifier, String),
    /// Right side (table.column)
    pub right: (QualifiedIdentifier, String),
}

/// Relation select field (for embedding).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelSelectField {
    /// Relation name
    pub name: String,
    /// Aggregate alias
    pub agg_alias: String,
    /// Join type
    pub join_type: JoinType,
    /// Whether this is a spread relation
    pub is_spread: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_coercible_field_simple() {
        let field = CoercibleField::simple("id", "integer");
        assert_eq!(field.name, "id");
        assert_eq!(field.ir_type, "integer");
        assert!(field.json_path.is_empty());
    }

    #[test]
    fn test_coercible_select_field() {
        let sel = CoercibleSelectField::with_alias("created_at", "timestamptz", "created");
        assert_eq!(sel.alias, Some("created".into()));
    }
}
