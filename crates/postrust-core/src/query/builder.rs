//! Query builder implementation.

use crate::error::Result;
use crate::plan::{
    CallParams, CallPlan, CoercibleFilter, CoercibleLogicTree, CoercibleOrderTerm,
    CoercibleSelectField, MutatePlan, ReadPlan, ReadPlanTree,
};
use postrust_sql::{escape_ident, from_qi, OrderExpr, SelectBuilder, SqlFragment, SqlParam};

/// Query builder for converting plans to SQL.
pub struct QueryBuilder;

impl QueryBuilder {
    /// Build a SELECT query from a read plan tree.
    pub fn build_read(tree: &ReadPlanTree) -> Result<SqlFragment> {
        Self::build_read_plan(&tree.root)
    }

    /// Build a SELECT query from a read plan.
    fn build_read_plan(plan: &ReadPlan) -> Result<SqlFragment> {
        let mut builder = SelectBuilder::new();

        // FROM clause
        let qi = &plan.from;
        if let Some(alias) = &plan.from_alias {
            builder = builder.from_table_as(
                &postrust_sql::identifier::QualifiedIdentifier::new(&qi.schema, &qi.name),
                alias,
            );
        } else {
            builder = builder.from_table(&postrust_sql::identifier::QualifiedIdentifier::new(
                &qi.schema, &qi.name,
            ));
        }

        // The rows are called what the FROM clause above calls them.
        let rows = plan.from_alias.as_deref().unwrap_or(&plan.from.name);

        // SELECT columns
        for field in &plan.select {
            let col_frag = Self::build_select_field(field, rows)?;
            builder = builder.column_raw(col_frag);
        }
        for condition in Self::build_conditions(plan)? {
            builder = builder.column_raw(condition);
        }

        // WHERE clauses
        for clause in &plan.where_clauses {
            let expr = Self::build_logic_tree(clause)?;
            builder = builder.where_raw(expr);
        }

        // GROUP BY. Selecting an aggregate alongside plain columns means one
        // row per distinct combination of those columns, so every one of them
        // has to be grouped -- PostgreSQL rejects the query otherwise.
        if plan.select.iter().any(|f| f.aggregate.is_some()) {
            // Not by what is only there to be ordered by. PostgreSQL refuses to
            // order by what the rows are not grouped by, and grouping by it
            // would answer something else.
            let plain = plan.select.iter().filter(|f| f.aggregate.is_none());
            for field in plain.filter(|f| !f.carries_order) {
                builder = builder.group_by(&field.field.name);
            }
        }

        // ORDER BY
        //
        // A term naming an embedded resource is left for the caller: it orders
        // by a column of another table, which this query has no way to reach.
        let rows = plan.from_alias.as_deref().unwrap_or(&plan.from.name);
        for term in plan.order.iter().filter(|t| t.relation.is_none()) {
            let order = Self::build_order_term(term, rows);
            builder = builder.order_by(order);
        }

        // LIMIT/OFFSET
        if let Some(limit) = plan.range.limit {
            builder = builder.limit(limit);
        }
        if plan.range.offset > 0 {
            builder = builder.offset(plan.range.offset);
        }

        Ok(builder.build())
    }

    /// The plan's [`ReadPlan::conditions`] as columns.
    fn build_conditions(plan: &ReadPlan) -> Result<Vec<SqlFragment>> {
        let build = |(position, condition): (usize, &CoercibleLogicTree)| {
            let mut frag = Self::build_logic_tree(condition)?.parens();
            frag.push(" AS ");
            frag.push(&escape_ident(&format!("{CONDITION_PREFIX}{position}")));
            Ok(frag)
        };
        plan.conditions.iter().enumerate().map(build).collect()
    }

    /// Build a SELECT field. `rows` is the name that the query's rows go by.
    fn build_select_field(field: &CoercibleSelectField, rows: &str) -> Result<SqlFragment> {
        let mut frag = SqlFragment::new();

        // As it would be in ORDER BY.
        if field.carries_order {
            frag.push(&Self::order_sql(&field.field, rows));
            frag.push(" AS ");
            frag.push(&escape_ident(&Self::output_name(field)));
            return Ok(frag);
        }

        // `*` reaches here only where the columns are not known ahead of time
        // -- a function's result, where the plan has no table to expand it
        // against. Quoting it would ask for a column literally named `*`.
        if field.field.name == "*" && field.aggregate.is_none() && field.cast.is_none() {
            frag.push("*");
            return Ok(frag);
        }

        // An aggregate other than a count gives a value of the type it is over,
        // or of one like it: the greatest array is an array, and a sum of
        // `real`s a `real`. So it needs the rendering that type does.
        let aggregate_as_json = match (&field.aggregate, &field.aggregate_cast, &field.cast) {
            (None, ..) => false,
            _ if field.native => false,
            (Some(_), Some(cast), _) => !decodable_cast(cast),
            (Some(crate::api_request::AggregateFunction::Count), None, _) => false,
            (Some(_), None, Some(cast)) => !decodable_cast(cast),
            (Some(_), None, None) => !decodable_type(&field.field.ir_type),
        };
        if aggregate_as_json {
            frag.push("to_jsonb(");
        }

        // Aggregate function
        if let Some(agg) = &field.aggregate {
            frag.push(agg.to_sql());
            frag.push("(");
        }

        // `count()` counts rows rather than a column's non-null values.
        if field.aggregate.is_some() && field.field.name.is_empty() {
            frag.push("*)");
            if let Some(cast) = &field.aggregate_cast {
                frag.push("::");
                frag.push(cast);
            }
            if aggregate_as_json {
                frag.push(")");
            }
            frag.push(" AS ");
            frag.push(&escape_ident(&Self::output_name(field)));
            return Ok(frag);
        }

        // A type this process cannot decode is rendered by PostgreSQL instead.
        //
        // The row converter maps a fixed set of built-in types and falls back
        // to reading a column as text, which fails outright for a type like a
        // PostGIS geometry -- the column came back as null. `to_jsonb` gives
        // the database's own rendering, which for a geometry is the GeoJSON
        // PostgREST returns. PostgREST gets it for free by building its whole
        // response in SQL; this is the same rendering, asked for by name.
        //
        // A column with a declared representation is already rendered by that
        // -- the schema said how the value is written on the wire, and the
        // generic fallback would render it some other way instead. A `bytea`
        // with a base64 representation came out as `\x` and hex, which is
        // PostgreSQL's rendering of bytes and not the schema's.
        let render_as_json = !field.native
            && field.aggregate.is_none()
            && field.cast.is_none()
            && field.field.transform.is_none()
            && field.field.json_path.is_empty()
            && !decodable_type(&field.field.ir_type);
        if render_as_json {
            let mut inner = SqlFragment::new();
            push_field_ref(&mut inner, &field.field);
            frag.push("to_jsonb(");
            frag.push(inner.sql());
            frag.push(") AS ");
            frag.push(&escape_ident(
                field.alias.as_deref().unwrap_or(&field.field.name),
            ));
            return Ok(frag);
        }

        // A cast to a type the row converter cannot read -- an array above
        // all, `oid_array_col::_int4` -- would come back null for the same
        // reason an unreadable column does, so the database renders the cast
        // value: `to_jsonb(col::_int4)`.
        let cast_as_json = !field.native
            && field.aggregate.is_none()
            && field
                .cast
                .as_deref()
                .is_some_and(|cast| !decodable_cast(cast));
        if cast_as_json {
            frag.push("to_jsonb(");
        }

        // Column name with JSON path.
        //
        // `::` binds tighter than `->>`, so a cast over a JSON path has to be
        // parenthesised: `settings ->> 'foo'::json` would cast the *key*
        // rather than the extracted value.
        let needs_parens = field.cast.is_some() && !field.field.json_path.is_empty();
        if needs_parens {
            frag.push("(");
        }
        // A transformer renders the column instead of this process: PostgREST
        // uses it for a schema's declared data representations, and it is also
        // how a value whose spelling depends on the session -- a `timestamptz`
        // under `Prefer: timezone` -- gets rendered where the session is.
        match &field.field.transform {
            Some(function) => {
                frag.push(function);
                frag.push("(");
                push_field_ref(&mut frag, &field.field);
                frag.push(")");
            }
            None => push_field_ref(&mut frag, &field.field),
        }
        if needs_parens {
            frag.push(")");
        }

        // Cast on the column, inside the aggregate.
        if let Some(cast) = &field.cast {
            frag.push("::");
            frag.push(cast);
        }

        if cast_as_json {
            frag.push(")");
        }

        // Close aggregate, then any cast applied to its result.
        if field.aggregate.is_some() {
            frag.push(")");
            if let Some(cast) = &field.aggregate_cast {
                frag.push("::");
                frag.push(cast);
            }
            if aggregate_as_json {
                frag.push(")");
            }
            // An aggregate is an expression, so it needs a name.
            frag.push(" AS ");
            frag.push(&escape_ident(&Self::output_name(field)));
            return Ok(frag);
        }

        // Alias
        //
        // An expression always needs one, or PostgreSQL labels the column
        // itself: `?column?` for a JSON path, `to_jsonb` for a value rendered
        // that way. A computed field's label would be the right name, but only
        // by coincidence of the two agreeing. A bare column names itself.
        let is_expression = field.field.transform.is_some()
            || !field.field.json_path.is_empty()
            || cast_as_json
            || field.field.computed.is_some();
        if field.alias.is_some() || is_expression {
            frag.push(" AS ");
            frag.push(&escape_ident(&Self::output_name(field)));
        }

        Ok(frag)
    }

    /// The name a selected field has in the result.
    ///
    /// The alias the request gave it, or else what PostgREST calls it: an
    /// aggregate is its function, lowercased, and a JSON path is the last key
    /// in it.
    pub fn output_name(field: &CoercibleSelectField) -> String {
        if let Some(alias) = &field.alias {
            return alias.clone();
        }
        match &field.aggregate {
            Some(_) if field.field.name.is_empty() => "count".to_string(),
            Some(aggregate) => aggregate.to_sql().to_lowercase(),
            None if field.field.transform.is_none() => {
                json_path_alias(&field.field.name, &field.field.json_path)
            }
            None => field.field.name.clone(),
        }
    }

    /// Build a logic tree.
    fn build_logic_tree(tree: &CoercibleLogicTree) -> Result<SqlFragment> {
        Self::build_logic_tree_in(None, tree)
    }

    /// The same, with every column qualified by a relation.
    ///
    /// An `UPDATE ... FROM` has the body's columns in scope alongside the
    /// table's, so a bare column name in the `WHERE` is ambiguous exactly
    /// when the request filters on a column it is also writing.
    fn build_logic_tree_in(
        qualifier: Option<&str>,
        tree: &CoercibleLogicTree,
    ) -> Result<SqlFragment> {
        match tree {
            CoercibleLogicTree::Expr {
                negated,
                op,
                children,
            } => {
                let sep = match op {
                    crate::api_request::LogicOperator::And => " AND ",
                    crate::api_request::LogicOperator::Or => " OR ",
                };

                let child_frags: Result<Vec<_>> = children
                    .iter()
                    .map(|child| Self::build_logic_tree_in(qualifier, child))
                    .collect();

                let mut combined = SqlFragment::join(sep, child_frags?).parens();

                if *negated {
                    let mut neg = SqlFragment::raw("NOT ");
                    neg.append(combined);
                    combined = neg;
                }

                Ok(combined)
            }
            CoercibleLogicTree::Stmt(filter) => Self::build_filter_in(qualifier, filter),
            CoercibleLogicTree::NullEmbed {
                negated,
                field_name,
            } => {
                let mut frag = SqlFragment::new();
                frag.push(&escape_ident(field_name));
                if *negated {
                    frag.push(" IS NOT NULL");
                } else {
                    frag.push(" IS NULL");
                }
                Ok(frag)
            }
        }
    }

    /// A column reference with its JSON path, as it appears in SQL.
    ///
    /// Exposed for ordering by an embedded resource's column, which is
    /// assembled outside the read plan.
    pub fn column_sql(field: &crate::plan::CoercibleField) -> String {
        Self::qualified_column_sql(None, field)
    }

    /// The same, with the column qualified by a relation alias.
    ///
    /// The alias belongs to the column, not to the expression around it:
    /// `to_jsonb(e2."settings")->'a'`, never `e2.to_jsonb(...)`, which reads
    /// as a function in a schema called `e2`.
    pub fn qualified_column_sql(
        qualifier: Option<&str>,
        field: &crate::plan::CoercibleField,
    ) -> String {
        let mut frag = SqlFragment::new();
        push_qualified_field_ref(&mut frag, qualifier, field);
        frag.sql().to_string()
    }

    /// Build the SQL for a single filter against a column of `pg_type`.
    ///
    /// Exposed for the embedding path, which applies filters inside a child
    /// subquery it assembles itself rather than through a full plan. Column
    /// names are left unqualified: inside the child's subselect the innermost
    /// `FROM` wins, so a bare name binds to the child. The caller is
    /// responsible for having checked the column exists there -- otherwise the
    /// name would resolve outward to the correlated parent instead.
    pub fn filter_sql(filter: &crate::api_request::Filter, pg_type: &str) -> Result<SqlFragment> {
        Self::filter_sql_with(filter, pg_type, None)
    }

    /// [`filter_sql`](Self::filter_sql) for a column whose schema declared how
    /// its values are written: `parser` reads the filter's value, as it does
    /// for a filter at the top level.
    pub fn filter_sql_with(
        filter: &crate::api_request::Filter,
        pg_type: &str,
        parser: Option<&str>,
    ) -> Result<SqlFragment> {
        let mut coercible = CoercibleFilter::from_filter(filter, pg_type);
        coercible.field.transform = parser.map(str::to_string);
        Self::build_filter(&coercible)
    }

    /// Build the SQL for a logic tree against a table whose column types
    /// `type_resolver` supplies.
    ///
    /// Exposed for the same reason as `filter_sql`: an embedded resource's
    /// `and=`/`or=` is applied inside a subquery the embedding path assembles
    /// itself, without going through a full plan.
    pub fn logic_sql<F>(
        tree: &crate::api_request::LogicTree,
        type_resolver: F,
    ) -> Result<SqlFragment>
    where
        F: Fn(&str) -> String + Copy,
    {
        Self::logic_sql_with(tree, type_resolver, |_| None)
    }

    /// [`logic_sql`](Self::logic_sql) where `parser` names, per column, the
    /// function that reads a filter's value for it (see
    /// [`filter_sql_with`](Self::filter_sql_with)).
    pub fn logic_sql_with<F, P>(
        tree: &crate::api_request::LogicTree,
        type_resolver: F,
        parser: P,
    ) -> Result<SqlFragment>
    where
        F: Fn(&str) -> String + Copy,
        P: Fn(&str) -> Option<String> + Copy,
    {
        fn attach<P: Fn(&str) -> Option<String> + Copy>(tree: &mut CoercibleLogicTree, parser: P) {
            match tree {
                CoercibleLogicTree::Expr { children, .. } => {
                    children.iter_mut().for_each(|child| attach(child, parser))
                }
                CoercibleLogicTree::Stmt(filter) => {
                    filter.field.transform = parser(&filter.field.name)
                }
                CoercibleLogicTree::NullEmbed { .. } => {}
            }
        }
        let mut coercible = CoercibleLogicTree::from_logic_tree(tree, type_resolver);
        attach(&mut coercible, parser);
        Self::build_logic_tree(&coercible)
    }

    fn build_filter(filter: &CoercibleFilter) -> Result<SqlFragment> {
        Self::build_filter_in(None, filter)
    }

    fn build_filter_in(qualifier: Option<&str>, filter: &CoercibleFilter) -> Result<SqlFragment> {
        let mut frag = SqlFragment::new();

        // Negation wraps the whole comparison. Placing `NOT` between the column
        // and the operator only parses for a few operators -- `col NOT LIKE $1`
        // is valid but `col NOT = $1` is a syntax error -- so the comparison is
        // parenthesised instead, which is correct for every operator.
        if filter.op_expr.negated {
            frag.push("NOT (");
        }

        // Column name.
        //
        // A text-search operator wants a `tsvector` on the left. A column that
        // is not already one is wrapped, so `text_search=fts.x` searches the
        // text instead of failing to find an operator. A domain over tsvector
        // is already one, hence the prefix test rather than an equality.
        //
        // The language belongs on both sides: `to_tsvector('french', col) @@
        // to_tsquery('french', $1)`. Left off the left-hand side the column is
        // lexed with the default configuration -- English -- and a French
        // query then matches nothing, quietly and with a 200.
        let to_tsvector = match &filter.op_expr.operation {
            crate::api_request::Operation::Fts { language, .. }
                if !filter.field.ir_type.starts_with("tsvector") =>
            {
                Some(language.clone())
            }
            _ => None,
        };
        if let Some(language) = &to_tsvector {
            frag.push("to_tsvector(");
            if let Some(language) = language {
                frag.push_typed_param(language.clone(), "regconfig");
                frag.push(", ");
            }
        }
        push_qualified_field_ref(&mut frag, qualifier, &filter.field);
        if to_tsvector.is_some() {
            frag.push(")");
        }

        // Filter values are always bound as text, so a comparison against a
        // non-text column needs an explicit cast on the placeholder -- without
        // it PostgreSQL rejects the query with `operator does not exist:
        // integer = text`. A JSON path already yields text, so it is left as-is.
        let cast = if filter.field.json_path.is_empty() {
            // A list of `char(n)` or `bit(n)` compares with none of the type that
            // is the same without a length.
            let pg_type = filter.field.ir_type.as_str();
            castable_type(pg_type)
                .filter(|cast| !matches!(*cast, "_varchar" | "_varbit") || *cast == pg_type)
                .or_else(|| qualified_name(pg_type))
        } else {
            // A JSON path leaves either `jsonb` (`->`) or `text` (`->>`) on the
            // left. Text needs no cast, but `jsonb = $1` with the placeholder
            // bound as text finds no operator, so the value is cast to match.
            json_path_result_cast(&filter.field.json_path)
        };

        // `match` is `~`, and on an `ltree` the right-hand side of `~` is an
        // `lquery` rather than another `ltree`: `path=match.*.Science` is a
        // pattern, not a path. Casting it to the column's own type -- which is
        // what every other operator wants -- finds no operator at all. The two
        // are of one schema, whichever that is, and PostgreSQL knows it.
        let cast = match (&filter.op_expr.operation, filter.field.ir_type.as_str()) {
            (
                crate::api_request::Operation::Quant {
                    op:
                        crate::api_request::QuantOperator::Match
                        | crate::api_request::QuantOperator::IMatch,
                    quantifier: None,
                    ..
                },
                name,
            ) if name.rsplit('.').next() == Some("ltree") => None,
            _ => cast,
        };
        // A schema that declared how one of its domains is written also
        // declared how it is read: the cast parses the value the client sent,
        // in its own spelling, rather than PostgreSQL's input function for the
        // type underneath.
        let parser = filter.field.transform.as_deref();
        let push_value = |frag: &mut SqlFragment, value: String| {
            if let Some(parser) = parser {
                frag.push(parser);
                frag.push("(");
                frag.push_param(value);
                frag.push(")");
                return;
            }
            match cast {
                Some(pg_type) => {
                    frag.push_typed_param(value, pg_type);
                }
                // A type that cannot be named here, whose schema need not be
                // the caller's to use, is left to PostgreSQL. It takes the
                // column's for a literal, and `text` for a parameter.
                None if filter.field.json_path.is_empty() => {
                    frag.push(&literal(&value));
                }
                None => {
                    frag.push_param(value);
                }
            }
        };

        // Operation
        match &filter.op_expr.operation {
            crate::api_request::Operation::Simple { op, value } => {
                frag.push(" ");
                frag.push(op.to_sql());
                frag.push(" ");
                push_value(&mut frag, value.clone());
            }
            crate::api_request::Operation::Quant {
                op,
                quantifier,
                value,
            } => {
                // PostgREST spells the LIKE wildcard `*` rather than `%`, and
                // maps it unconditionally -- `*` is never a literal asterisk in
                // a like/ilike operand. Other operators take the value as-is,
                // so `match`/`imatch` regexes keep their own `*`.
                let value = &match op {
                    crate::api_request::QuantOperator::Like
                    | crate::api_request::QuantOperator::ILike => value.replace('*', "%"),
                    _ => value.clone(),
                };
                frag.push(" ");
                frag.push(op.to_sql());
                frag.push(" ");
                // PostgREST writes a `like`/`ilike` operand as an untyped
                // literal (`SqlFragment.hs`), so PostgreSQL resolves the
                // operator from the column's type and what it makes of the
                // text -- and says `color ~~* unknown` where there is none,
                // rather than a type this side chose. It is neither parsed by
                // a column's representation nor cast to the column's type.
                // The literal is quoted by `quote_literal`: a bound parameter
                // would carry the type `text`.
                if matches!(
                    op,
                    crate::api_request::QuantOperator::Like
                        | crate::api_request::QuantOperator::ILike
                ) {
                    match quantifier {
                        Some(crate::api_request::OpQuantifier::Any) => {
                            frag.push("ANY(");
                        }
                        Some(crate::api_request::OpQuantifier::All) => {
                            frag.push("ALL(");
                        }
                        None => {}
                    };
                    frag.push(&literal(value));
                    if quantifier.is_some() {
                        frag.push(")");
                    }
                } else if let Some(q) = quantifier {
                    match q {
                        crate::api_request::OpQuantifier::Any => frag.push("ANY("),
                        crate::api_request::OpQuantifier::All => frag.push("ALL("),
                    };
                    // A quantified comparison takes an array of the column's
                    // type. Array-typed columns are already handled by the
                    // element cast, so they are left alone.
                    match cast.filter(|t| !t.starts_with('_')) {
                        Some(pg_type) => {
                            frag.push_typed_param(value.clone(), &format!("{}[]", pg_type));
                        }
                        // As a literal it is a list of the column's type.
                        None => {
                            frag.push(&literal(value));
                        }
                    }
                    frag.push(")");
                } else {
                    push_value(&mut frag, value.clone());
                }
            }
            crate::api_request::Operation::In(values) if values.is_empty() => {
                // `IN ()` is a syntax error. The empty array says the same
                // thing and is a single expression, so it needs no parentheses
                // of its own wherever the filter ends up. It is false for
                // every value, nulls included, which is what makes `not.in.()`
                // match everything.
                frag.push(" = ANY('{}')");
            }
            crate::api_request::Operation::In(values) => {
                frag.push(" IN (");
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        frag.push(", ");
                    }
                    push_value(&mut frag, v.clone());
                }
                frag.push(")");
            }
            crate::api_request::Operation::Is(is_val) => {
                frag.push(" IS ");
                frag.push(is_val.to_sql());
            }
            crate::api_request::Operation::IsDistinctFrom(value) => {
                frag.push(" IS DISTINCT FROM ");
                push_value(&mut frag, value.clone());
            }
            crate::api_request::Operation::Fts {
                op,
                language,
                value,
            } => {
                frag.push(" @@ ");
                frag.push(op.to_function());
                frag.push("(");
                if let Some(lang) = language {
                    // The text-search functions take their configuration as a
                    // `regconfig`, and there is no `to_tsquery(text, text)` to
                    // fall back on -- bound as plain text the call resolves to
                    // no function at all.
                    frag.push_typed_param(lang.clone(), "regconfig");
                    frag.push(", ");
                }
                // The query is text whatever the column holds, so it never
                // takes the column's own cast.
                frag.push_param(value.clone());
                frag.push(")");
            }
        }

        if filter.op_expr.negated {
            frag.push(")");
        }

        Ok(frag)
    }

    /// What a term of the order sorts by.
    fn order_sql(field: &crate::plan::CoercibleField, rows: &str) -> String {
        // A computed field is a call, not a column, and ordering by its name
        // asks for a column the table does not have. Everything that reads a
        // field reference has to go through the same place, or the ones that
        // do not silently mean something else.
        if field.json_path.is_empty() && field.computed.is_none() {
            Self::qualified_column_sql(Some(rows), field)
        } else {
            let mut frag = SqlFragment::new();
            push_field_ref(&mut frag, field);
            // `OrderExpr` carries SQL and no parameters, so anything bound
            // here would be dropped and every `$n` after it would be reading
            // the wrong value -- silently, and only for the requests that take
            // this branch. Nothing on this path binds today; this is what says
            // so when something starts to.
            debug_assert!(
                frag.params().is_empty(),
                "an ORDER BY term bound a parameter, which this discards: {}",
                frag.sql()
            );
            frag.sql().to_string()
        }
    }

    /// Build an ORDER BY term over `rows`, the name the rows go by.
    ///
    /// A column is written with that name. On its own it would mean the column
    /// of the *result*, where there is one of the same name, and what is
    /// selected there need not sort alike: an enum that is rendered as JSON
    /// sorts by its letters, and an alias is another column altogether.
    fn build_order_term(term: &CoercibleOrderTerm, rows: &str) -> OrderExpr {
        let mut order = OrderExpr::raw(Self::order_sql(&term.field, rows));

        if let Some(dir) = &term.direction {
            order = match dir {
                crate::api_request::OrderDirection::Asc => order.asc(),
                crate::api_request::OrderDirection::Desc => order.desc(),
            };
        }

        if let Some(nulls) = &term.nulls {
            order = match nulls {
                crate::api_request::OrderNulls::First => order.nulls_first(),
                crate::api_request::OrderNulls::Last => order.nulls_last(),
            };
        }

        order
    }

    /// Build a mutation query.
    pub fn build_mutate(plan: &MutatePlan) -> Result<SqlFragment> {
        match plan {
            MutatePlan::Insert {
                target,
                columns,
                body,
                on_conflict,
                where_clauses,
                returning,
                reports_inserted,
                counts_inserted,
                apply_defaults,
                ..
            } => {
                let qi = postrust_sql::identifier::QualifiedIdentifier::new(
                    &target.schema,
                    &target.name,
                );

                let mut frag = SqlFragment::new();
                frag.push("INSERT INTO ");
                frag.push(&from_qi(&qi));

                let object = body
                    .as_ref()
                    .map(|body| String::from_utf8_lossy(body).trim_start().starts_with('{'))
                    .unwrap_or(true);

                match (body, columns.is_empty()) {
                    // A body naming no columns inserts rows of defaults -- one
                    // for `{}`, and one per element for an array, which is
                    // none at all for `[]`. `SELECT` with no columns is what
                    // says "a row, whatever the table's defaults are".
                    (Some(body), true) if !object => {
                        frag.push(" SELECT FROM (SELECT ");
                        frag.push_param(String::from_utf8_lossy(body).into_owned());
                        frag.push(
                            "::json AS json_data) pgrst_payload, LATERAL \
                             (SELECT FROM json_array_elements(pgrst_payload.json_data)) pgrst_body",
                        );
                    }
                    (_, true) => {
                        frag.push(" DEFAULT VALUES");
                    }
                    (Some(body), false) => {
                        frag.push(" (");
                        push_column_list(&mut frag, columns);
                        frag.push(") SELECT ");
                        for (i, column) in columns.iter().enumerate() {
                            if i > 0 {
                                frag.push(", ");
                            }
                            frag.push("pgrst_body.");
                            frag.push(&escape_ident(&column.name));
                        }
                        frag.push(" ");
                        push_json_body(&mut frag, columns, body, false, *apply_defaults);

                        // PUT names the row in the URL as well as in the body,
                        // and the two have to agree. The conditions are
                        // written against the body, so a row naming another
                        // key is left unwritten rather than writing the wrong
                        // one -- and the count that comes back then says
                        // whether the request meant exactly one row.
                        let merging = matches!(
                            on_conflict,
                            Some((crate::api_request::PreferResolution::MergeDuplicates, _))
                        );
                        let count = *counts_inserted && merging;
                        if !where_clauses.is_empty() || count {
                            frag.push(" WHERE ");
                            // First, so every candidate row is counted
                            // whether or not the conditions then keep it.
                            if count {
                                frag.push(&inserted_counter(true));
                                if !where_clauses.is_empty() {
                                    frag.push(" AND ");
                                }
                            }
                            for (i, clause) in where_clauses.iter().enumerate() {
                                if i > 0 {
                                    frag.push(" AND ");
                                }
                                frag.append(Self::build_logic_tree_in(Some("pgrst_body"), clause)?);
                            }
                        }
                    }
                    (None, false) => {
                        frag.push(" DEFAULT VALUES");
                    }
                }

                if let Some((resolution, conflict_cols)) = on_conflict {
                    frag.push(" ON CONFLICT (");
                    for (i, column) in conflict_cols.iter().enumerate() {
                        if i > 0 {
                            frag.push(", ");
                        }
                        frag.push(&escape_ident(column));
                    }
                    frag.push(") DO ");
                    match resolution {
                        crate::api_request::PreferResolution::IgnoreDuplicates => {
                            frag.push("NOTHING");
                        }
                        crate::api_request::PreferResolution::MergeDuplicates
                            if columns.is_empty() =>
                        {
                            frag.push("NOTHING");
                        }
                        crate::api_request::PreferResolution::MergeDuplicates => {
                            frag.push("UPDATE SET ");
                            for (i, column) in columns.iter().enumerate() {
                                if i > 0 {
                                    frag.push(", ");
                                }
                                frag.push(&escape_ident(&column.name));
                                frag.push(" = EXCLUDED.");
                                frag.push(&escape_ident(&column.name));
                            }
                            // A row that conflicted was not created after all.
                            if *counts_inserted {
                                frag.push(" WHERE ");
                                frag.push(&inserted_counter(false));
                            }
                        }
                    }
                }

                push_returning(&mut frag, &target.name, returning);

                // Whether each row was inserted or merged into an existing
                // one, which is the difference between 201 and 200 and is
                // knowable only here: `xmax` is zero on a row this statement
                // created and non-zero on one it updated.
                if on_conflict.is_some() && *reports_inserted && !returning.is_empty() {
                    if *counts_inserted {
                        // The running count, read once the row has been
                        // counted: above zero as soon as any row was created.
                        frag.push(", (coalesce(nullif(current_setting('pgrst.inserted', true), '')::int, 0) > 0) AS ");
                    } else {
                        frag.push(", (xmax = 0) AS ");
                    }
                    frag.push(&escape_ident(INSERTED_COLUMN));
                }

                Ok(frag)
            }

            MutatePlan::Update {
                target,
                columns,
                body,
                where_clauses,
                returning,
                apply_defaults,
                ..
            } => {
                let qi = postrust_sql::identifier::QualifiedIdentifier::new(
                    &target.schema,
                    &target.name,
                );

                // An update that assigns nothing is not valid SQL, and it is
                // also not an error: `PATCH` with `{}` matches rows and
                // changes none of them. Selecting no rows from the table gives
                // the same answer with the same column names, which is what a
                // `?select=` over the result needs.
                if columns.is_empty() || body.is_none() {
                    let mut frag = SqlFragment::new();
                    frag.push("SELECT * FROM ");
                    frag.push(&from_qi(&qi));
                    frag.push(" WHERE false");
                    return Ok(frag);
                }

                let body = body.as_ref().expect("checked above");
                let mut frag = SqlFragment::new();
                frag.push("UPDATE ");
                frag.push(&from_qi(&qi));
                frag.push(" SET ");
                for (i, column) in columns.iter().enumerate() {
                    if i > 0 {
                        frag.push(", ");
                    }
                    frag.push(&escape_ident(&column.name));
                    frag.push(" = pgrst_body.");
                    frag.push(&escape_ident(&column.name));
                }
                frag.push(" ");
                push_json_body(&mut frag, columns, body, true, *apply_defaults);

                if !where_clauses.is_empty() {
                    frag.push(" WHERE ");
                    for (i, clause) in where_clauses.iter().enumerate() {
                        if i > 0 {
                            frag.push(" AND ");
                        }
                        frag.append(Self::build_logic_tree_in(Some(&target.name), clause)?);
                    }
                }

                push_returning(&mut frag, &target.name, returning);
                Ok(frag)
            }

            MutatePlan::Delete {
                target,
                where_clauses,
                returning,
            } => {
                let qi = postrust_sql::identifier::QualifiedIdentifier::new(
                    &target.schema,
                    &target.name,
                );

                let mut frag = SqlFragment::new();
                frag.push("DELETE FROM ");
                frag.push(&from_qi(&qi));

                if !where_clauses.is_empty() {
                    frag.push(" WHERE ");
                    for (i, clause) in where_clauses.iter().enumerate() {
                        if i > 0 {
                            frag.push(" AND ");
                        }
                        frag.append(Self::build_logic_tree(clause)?);
                    }
                }

                push_returning(&mut frag, &target.name, returning);
                Ok(frag)
            }
        }
    }

    /// Build an RPC call query.
    pub fn build_call(plan: &CallPlan, read: Option<&ReadPlanTree>) -> Result<SqlFragment> {
        let qi = postrust_sql::identifier::QualifiedIdentifier::new(
            &plan.function.schema,
            &plan.function.name,
        );

        // The call itself is the source of rows; the read plan, when there is
        // one, shapes them exactly as it would shape a table's.
        // A result this process cannot decode is rendered by the database,
        // exactly as a column of such a type is. Without it a function
        // returning `xml` or `bytea` answered null.
        // A composite return -- OUT parameters, `RETURNS TABLE`, a row type --
        // already expands to its own columns, and wrapping it would bury them
        // under the function's name.
        // A bare `record` is the other case: PostgreSQL will not put one in a
        // `FROM` clause without being told its columns, but it will hand the
        // value straight to `to_jsonb`, which reads the names off the record
        // itself. That is where `returns_record()` gets `{"id": 1, ...}` from
        // without anyone having declared what its columns are.
        // A function whose return type is a media-type domain has already
        // produced the response body. Wrapping it in JSON would make the
        // response a JSON string *about* a PNG rather than the PNG.
        let render_as_json = read.is_none()
            && plan.media_type.is_none()
            && !plan.returns_composite
            && plan
                .return_type
                .as_deref()
                .map(|t| !decodable_type(t) || t == "record")
                .unwrap_or(false);

        let mut frag = SqlFragment::new();
        frag.push("SELECT ");
        if render_as_json {
            // Called in the select list rather than the `FROM`: a
            // set-returning function there still yields a row per result, and
            // a `record` needs no column list to be called this way.
            frag.push("to_jsonb(pgrst_call.pgrst_scalar) AS ");
            frag.push(&escape_ident(&plan.function.name));
            frag.push(" FROM (SELECT ");
            frag.push(&from_qi(&qi));
            frag.push("(");
        }
        let rows = match read.map(|tree| tree.root.from.name.as_str()) {
            None | Some("") => &plan.function.name,
            Some(alias) => alias,
        };
        match read.filter(|tree| !tree.root.select.is_empty()) {
            Some(tree) => {
                for (i, field) in tree.root.select.iter().enumerate() {
                    if i > 0 {
                        frag.push(", ");
                    }
                    let column = Self::build_select_field(field, rows)?;
                    frag.append(column);
                }
                for condition in Self::build_conditions(&tree.root)? {
                    frag.push(", ");
                    frag.append(condition);
                }
            }
            None if !render_as_json => push_declared_columns(&mut frag, plan),
            None => {}
        }
        if !render_as_json {
            frag.push(" FROM ");
            frag.push(&from_qi(&qi));
            frag.push("(");
        }

        // Arguments come off the wire as strings. Casting each one to the type
        // the function actually declares is what lets PostgreSQL resolve the
        // signature; binding everything as `text` only works for text-taking
        // functions. An argument the schema cache doesn't know is left
        // untyped, so PostgreSQL applies its own inference rather than failing.
        // A null is a bound parameter too, so a call with a null and one with
        // a value keep the same statement shape for prepared statements.
        let declared_type = |name: &str| {
            plan.param_types
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, t)| t.clone())
        };

        match &plan.params {
            CallParams::Named(params) => {
                for (i, (name, value)) in params.iter().enumerate() {
                    if i > 0 {
                        frag.push(", ");
                    }
                    // A variadic parameter is passed as the whole tail, which
                    // is what `VARIADIC` says; `v => array[...]` finds no
                    // function, since no signature takes an array there.
                    if plan.variadic_params.iter().any(|v| v == name) {
                        frag.push("VARIADIC ");
                        frag.push(&escape_ident(name));
                        frag.push(" := ");
                    } else {
                        frag.push(&escape_ident(name));
                        frag.push(" => ");
                    }
                    match (value, declared_type(name)) {
                        (None, Some(pg_type)) => frag.push_typed_param(SqlParam::Null, &pg_type),
                        (None, None) => frag.push_param(SqlParam::Null),
                        (Some(value), Some(pg_type)) => {
                            frag.push_typed_param(SqlParam::Text(value.clone()), &pg_type)
                        }
                        (Some(value), None) => frag.push_param(SqlParam::Text(value.clone())),
                    };
                }
            }
            CallParams::Positional(values) => {
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        frag.push(", ");
                    }
                    match (value, plan.param_types.get(i)) {
                        (None, Some((_, pg_type))) => {
                            frag.push_typed_param(SqlParam::Null, pg_type)
                        }
                        (None, None) => frag.push_param(SqlParam::Null),
                        (Some(value), Some((_, pg_type))) => {
                            frag.push_typed_param(SqlParam::Text(value.clone()), pg_type)
                        }
                        (Some(value), None) => frag.push_param(SqlParam::Text(value.clone())),
                    };
                }
            }
            CallParams::SingleObject(body) => {
                let body_str = String::from_utf8_lossy(body);
                frag.push_param(SqlParam::Text(body_str.to_string()));
            }
            CallParams::SingleUnnamed { body, pg_type } => {
                match body {
                    Some(body) => frag.push_typed_param(
                        SqlParam::Text(String::from_utf8_lossy(body).into_owned()),
                        pg_type,
                    ),
                    // No body is that parameter's null. Casting it is what
                    // tells PostgreSQL which signature is meant, where the
                    // name carries more than one.
                    None => frag.push(&format!("NULL::{}", pg_type)),
                };
            }
            CallParams::None => {}
        }

        frag.push(")");
        if render_as_json {
            frag.push(" AS pgrst_scalar) pgrst_call");
        }

        // A function returning a table's rows is aliased to that table.
        //
        // PostgreSQL names the range-table entry after the *function*, so
        // `FROM test.search(...)` puts `search` in scope and not `items`. An
        // unqualified column resolves either way, there being only one entry
        // to resolve against -- which is why filters and ordering always
        // worked and hid this. A computed column does not: it is a function of
        // the whole row, written `test.always_true(items)`, and naming the row
        // is the whole point of it. Unaliased, that is `column "items" does
        // not exist` for a field the same request answers over the table
        // itself.
        if let Some(alias) = read.map(|tree| tree.root.from.name.as_str()) {
            if !render_as_json && !alias.is_empty() {
                frag.push(" AS ");
                frag.push(&escape_ident(alias));
            }
        }

        // Filters, ordering and paging over the returned rows.
        if let Some(tree) = read {
            for (i, clause) in tree.root.where_clauses.iter().enumerate() {
                frag.push(if i == 0 { " WHERE " } else { " AND " });
                let expr = Self::build_logic_tree(clause)?;
                frag.append(expr);
            }

            // As over a table: one row for each combination of the plain columns.
            let select = &tree.root.select;
            if select.iter().any(|f| f.aggregate.is_some()) {
                let plain = select
                    .iter()
                    .filter(|f| f.aggregate.is_none() && !f.carries_order);
                for (i, field) in plain.enumerate() {
                    frag.push(if i == 0 { " GROUP BY " } else { ", " });
                    frag.push(&escape_ident(&field.field.name));
                }
            }

            for (i, term) in tree.root.order.iter().enumerate() {
                frag.push(if i == 0 { " ORDER BY " } else { ", " });
                let order = Self::build_order_term(term, rows).into_fragment();
                frag.append(order);
            }

            if let Some(limit) = tree.root.range.limit {
                frag.push(&format!(" LIMIT {}", limit));
            }
            if tree.root.range.offset > 0 {
                frag.push(&format!(" OFFSET {}", tree.root.range.offset));
            }
        }

        Ok(frag)
    }
}

/// Return the type to cast a bound filter value to, if it is safe to do so.
///
/// The type name is interpolated into SQL, so only bare type names are
/// accepted: anything else (an empty type, a parameterised type such as
/// `character varying(255)`, or the `ARRAY`/`USER-DEFINED` placeholders that
/// `information_schema` reports) yields `None` and the value is bound
/// uncast, preserving the previous behaviour.
/// What the names of the columns that relationships join on begin with.
pub const JOIN_PREFIX: &str = "pgrst_join_";

/// What the names of the columns that answer [`ReadPlan::conditions`] begin with.
pub const CONDITION_PREFIX: &str = "pgrst_where_";

/// What the names of the columns that carry a term of the order begin with, for
/// the query around to order by.
pub const ORDER_PREFIX: &str = "pgrst_order_";

/// The column that says whether a row was created or merged into.
pub const INSERTED_COLUMN: &str = "pgrst_inserted";

/// PostgREST's `pgrst.inserted` counter (SqlFragment.hs addConfigPgrstInserted):
/// raised for each candidate row, lowered for each one that conflicted. The
/// comparison keeps the condition true -- it is evaluated only for its effect.
fn inserted_counter(add: bool) -> String {
    let (symbol, sentinel) = if add { ("+", "0") } else { ("-", "-1") };
    format!(
        "set_config('pgrst.inserted', (coalesce(nullif(current_setting('pgrst.inserted', true), '')::int, 0) {} 1)::text, true) <> '{}'",
        symbol, sentinel
    )
}

/// The columns a mutation writes, as a comma-separated identifier list.
fn push_column_list(frag: &mut SqlFragment, columns: &[crate::plan::CoercibleField]) {
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            frag.push(", ");
        }
        frag.push(&escape_ident(&column.name));
    }
}

/// The `FROM` clause that turns a JSON body into rows of the table's columns.
///
/// The body is read as a record set of exactly the columns being written, each
/// typed as the column is -- or as `json`, where a data representation is going
/// to parse it -- so PostgreSQL does the conversion and this process never has
/// to guess at a literal's spelling.
///
/// `single` reads one object rather than an array, which is what a `PATCH`
/// body is.
fn push_json_body(
    frag: &mut SqlFragment,
    columns: &[crate::plan::CoercibleField],
    body: &bytes::Bytes,
    single: bool,
    apply_defaults: bool,
) {
    let body = String::from_utf8_lossy(body).into_owned();
    let object = body.trim_start().starts_with('{');

    // `Prefer: missing=default` asks for a column the body left out to take
    // the value the table would have given it, rather than null. The defaults
    // are merged underneath the body, so anything the body did name still
    // wins -- which is why this is `defaults || body` and not the reverse.
    let defaults: Vec<&crate::plan::CoercibleField> = match apply_defaults {
        true => columns.iter().filter(|c| c.default.is_some()).collect(),
        false => Vec::new(),
    };
    let merged = !defaults.is_empty();

    frag.push("FROM (SELECT ");
    frag.push_param(body);
    frag.push(match merged {
        true => "::jsonb AS json_data) pgrst_payload, ",
        false => "::json AS json_data) pgrst_payload, ",
    });

    if merged {
        let mut pairs = String::new();
        for (i, column) in defaults.iter().enumerate() {
            if i > 0 {
                pairs.push_str(", ");
            }
            pairs.push_str(&format!(
                "{}, {}",
                postrust_sql::quote_literal(&column.name),
                column.default.as_deref().unwrap_or("NULL")
            ));
        }
        frag.push(match object {
            true => "LATERAL (SELECT jsonb_build_object(",
            false => "LATERAL (SELECT jsonb_agg(jsonb_build_object(",
        });
        frag.push(&pairs);
        frag.push(match object {
            true => ") || pgrst_payload.json_data AS val) pgrst_defaults, ",
            false => {
                ") || pgrst_element) AS val \
                 FROM jsonb_array_elements(pgrst_payload.json_data) pgrst_element) \
                 pgrst_defaults, "
            }
        });
    }

    frag.push("LATERAL (SELECT ");
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            frag.push(", ");
        }
        match &column.transform {
            Some(parser) => {
                frag.push(parser);
                frag.push("(");
                frag.push(&escape_ident(&column.name));
                frag.push(") AS ");
                frag.push(&escape_ident(&column.name));
            }
            None => {
                frag.push(&escape_ident(&column.name));
            }
        }
    }
    // `json_to_record` takes one object and `json_to_recordset` an array, and
    // which one the body is is the body's own business -- an update written
    // with a one-element array is still an update. What makes it single is the
    // `LIMIT 1` below, not a claim about the body's shape: reading an array
    // with `json_to_record` is an error about `populate_composite` that says
    // nothing to the client that sent it.
    frag.push(match (merged, object) {
        (false, true) => " FROM json_to_record(pgrst_payload.json_data) AS _(",
        (false, false) => " FROM json_to_recordset(pgrst_payload.json_data) AS _(",
        (true, true) => " FROM jsonb_to_record(pgrst_defaults.val) AS _(",
        (true, false) => " FROM jsonb_to_recordset(pgrst_defaults.val) AS _(",
    });
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            frag.push(", ");
        }
        frag.push(&escape_ident(&column.name));
        frag.push(" ");
        let pg_type = column.ir_type.as_str();
        frag.push(
            castable_type(pg_type)
                .or_else(|| qualified_name(pg_type))
                .unwrap_or("text"),
        );
    }
    // One paren closes the column definition list; the `LIMIT 1` then applies
    // to the lateral subquery, whose own paren closes after it.
    //
    // An update writes one set of values however many the body offers, so it
    // takes the first. Without this an array body of two objects would update
    // every matching row twice over.
    frag.push(match single {
        true => ") LIMIT 1) pgrst_body",
        false => ")) pgrst_body",
    });
}

/// The column a mutation returns when the response reads none of its own.
///
/// It exists to be counted, never to be read: the body is empty in every case
/// that produces it.
pub const AFFECTED_COLUMN: &str = "pgrst_affected";

/// Column carrying the written row whole, for a computed relationship.
///
/// A computed relationship is a function of the parent row, and after a
/// mutation the parent is a CTE whose row type is anonymous -- `record`, which
/// PostgreSQL will not cast to the table's composite type. Inside the
/// statement the real table is still in scope, so the row is taken there,
/// where a bare reference to it yields the composite, and travels out through
/// `RETURNING` as an ordinary column. It is stripped from the response like
/// any other column added for embedding.
pub const PARENT_ROW_COLUMN: &str = "pgrst_parent_row";

/// The `RETURNING` list, qualified by the relation being written.
///
/// `RETURNING` sees everything in the statement's scope, which for an
/// `UPDATE ... FROM` includes the body -- and a bare column name there is
/// ambiguous for every column the update writes.
fn push_returning(frag: &mut SqlFragment, relation: &str, returning: &[String]) {
    // A statement whose result nothing reads still has to say how many rows it
    // touched, and the count is the number of rows it returns. A constant is
    // what says "one row per row affected" without naming a column the caller
    // may not be allowed to read.
    if returning.is_empty() {
        frag.push(" RETURNING 1 AS ");
        frag.push(&escape_ident(AFFECTED_COLUMN));
        return;
    }
    frag.push(" RETURNING ");
    for (i, column) in returning.iter().enumerate() {
        if i > 0 {
            frag.push(", ");
        }
        // The row itself, not a column of it. A bare reference to the relation
        // is the whole row typed as the table's composite, which is the one
        // thing a computed relationship can be called with -- and this is the
        // only place it can be taken, because one level up the CTE has turned
        // it into a `record`.
        if column == PARENT_ROW_COLUMN {
            frag.push(&escape_ident(relation));
            frag.push(" AS ");
            frag.push(&escape_ident(PARENT_ROW_COLUMN));
            continue;
        }
        frag.push(&escape_ident(relation));
        frag.push(".");
        frag.push(&escape_ident(column));
    }
}

/// A column reference, converted to JSON first where the path requires it.
fn push_field_ref(frag: &mut SqlFragment, field: &crate::plan::CoercibleField) {
    push_qualified_field_ref(frag, None, field)
}

/// The same, with the column qualified by a relation alias.
fn push_qualified_field_ref(
    frag: &mut SqlFragment,
    qualifier: Option<&str>,
    field: &crate::plan::CoercibleField,
) {
    // A computed field is a function of the whole row. PostgreSQL would also
    // accept `items.always_true` and resolve it to the same call, but only
    // where the reference is qualified by the relation -- which a bare column
    // name here is not -- so the call is written out.
    let column = match &field.computed {
        Some(computed) => format!(
            "{}.{}({}::{}.{})",
            escape_ident(&computed.function.schema),
            escape_ident(&computed.function.name),
            escape_ident(&computed.relation),
            escape_ident(&computed.row_type.schema),
            escape_ident(&computed.row_type.name),
        ),
        None => match qualifier {
            Some(alias) => format!("{}.{}", escape_ident(alias), escape_ident(&field.name)),
            None => escape_ident(&field.name),
        },
    };

    if field.to_json {
        frag.push("to_jsonb(");
        frag.push(&column);
        frag.push(")");
    } else {
        frag.push(&column);
    }
    push_json_path(frag, &field.json_path);
}

/// Project the columns a function declares, rather than asking for `*`.
///
/// `*` is all a caller can write when the result has no table behind it, and
/// it leaves a column of a type this process cannot decode to arrive as null.
/// Naming the columns is what lets those be rendered by the database, exactly
/// as a table's are. A function that declares none still gets `*`: there is
/// nothing better to say.
fn push_declared_columns(frag: &mut SqlFragment, plan: &crate::plan::CallPlan) {
    if plan.output_columns.is_empty() {
        frag.push("*");
        return;
    }

    for (i, (name, pg_type)) in plan.output_columns.iter().enumerate() {
        if i > 0 {
            frag.push(", ");
        }
        match decodable_type(pg_type) {
            true => {
                frag.push(&escape_ident(name));
            }
            false => {
                frag.push("to_jsonb(");
                frag.push(&escape_ident(name));
                frag.push(") AS ");
                frag.push(&escape_ident(name));
            }
        }
    }
}

/// The type a JSON path leaves on the left of a comparison.
///
/// `None` for a path ending in `->>`, which is already text -- the type filter
/// values are bound as, so no cast is wanted.
fn json_path_result_cast(path: &crate::api_request::JsonPath) -> Option<&'static str> {
    use crate::api_request::JsonOperation;
    match path.last()? {
        JsonOperation::Arrow(_) => Some("jsonb"),
        JsonOperation::DoubleArrow(_) => None,
    }
}

/// Append a JSON path to a column reference: `"data" -> 'a' ->> 'b'`.
///
/// Keys are emitted as string literals and indices as bare integers, which is
/// what distinguishes `data->'1'` from `data->1` in PostgreSQL. A key is
/// whatever the client wrote up to the next `,`, `(`, `)`, `:` or arrow --
/// quotes and backslashes included -- so it is written by `quote_literal`,
/// which keeps it one literal whatever `standard_conforming_strings` is.
fn push_json_path(frag: &mut SqlFragment, path: &crate::api_request::JsonPath) {
    use crate::api_request::{JsonOperand, JsonOperation};

    for operation in path {
        let (arrow, operand) = match operation {
            JsonOperation::Arrow(operand) => ("->", operand),
            JsonOperation::DoubleArrow(operand) => ("->>", operand),
        };

        frag.push(" ");
        frag.push(arrow);
        frag.push(" ");

        match operand {
            JsonOperand::Key(key) => {
                frag.push(&postrust_sql::quote_literal(key));
            }
            JsonOperand::Idx(index) => {
                frag.push(&index.to_string());
            }
        }
    }
}

/// The name PostgREST gives an unaliased JSON path expression.
///
/// The last key in the path wins -- `data->a->>b` is reported as `b`. A path
/// that ends in an array index has no name to take, so it keeps the column's.
fn json_path_alias(column: &str, path: &crate::api_request::JsonPath) -> String {
    use crate::api_request::{JsonOperand, JsonOperation};

    path.iter()
        .rev()
        .find_map(|operation| match operation {
            JsonOperation::Arrow(JsonOperand::Key(key))
            | JsonOperation::DoubleArrow(JsonOperand::Key(key)) => Some(key.clone()),
            _ => None,
        })
        .unwrap_or_else(|| column.to_string())
}

/// Whether this process can decode a column of this type.
///
/// The row converter maps a fixed set of types by name and otherwise reads the
/// column as text, which only works for what PostgreSQL will hand over as
/// text. Anything else -- `xml`, `bytea`, an array, a PostGIS geometry -- fails
/// to decode and the column comes back null, so it is rendered in the database
/// instead. An empty type is a field with no column behind it, such as
/// `count()`, and never reaches this.
///
/// `time with time zone` is one that fails, and `real` one that comes back with
/// digits it does not have, read as the double that JSON's numbers are.
fn decodable_type(data_type: &str) -> bool {
    matches!(
        data_type,
        "" | "smallint"
            | "integer"
            | "bigint"
            | "numeric"
            | "decimal"
            | "double precision"
            | "boolean"
            | "text"
            | "character varying"
            | "character"
            | "name"
            | "date"
            | "time"
            | "time without time zone"
            | "timestamp"
            | "timestamp without time zone"
            | "timestamp with time zone"
            | "uuid"
            | "json"
            | "jsonb"
    )
}

/// Whether a column cast to `cast` comes back in a type the row converter
/// reads natively: what it maps by name, and what it reads as text.
fn decodable_cast(cast: &str) -> bool {
    if cast.starts_with('_') || cast.ends_with("[]") {
        return false;
    }
    matches!(
        cast.to_ascii_lowercase().as_str(),
        "smallint"
            | "int2"
            | "integer"
            | "int"
            | "int4"
            | "bigint"
            | "int8"
            | "double precision"
            | "float8"
            | "numeric"
            | "decimal"
            | "boolean"
            | "bool"
            | "text"
            | "varchar"
            | "character varying"
            | "char"
            | "character"
            | "bpchar"
            | "name"
            | "citext"
            | "date"
            | "time"
            | "time without time zone"
            | "timestamp"
            | "timestamp without time zone"
            | "timestamp with time zone"
            | "timestamptz"
            | "uuid"
            | "json"
            | "jsonb"
    )
}

/// `name` where it is a type with its schema as `quote_ident` writes the two,
/// `shop."Kind"`, which is how the schema cache has them.
fn qualified_name(name: &str) -> Option<&str> {
    let mut rest = name;
    for part in 0..2 {
        if part == 1 {
            rest = rest.strip_prefix('.')?;
        }
        let end = match rest.strip_prefix('"') {
            Some(quoted) => {
                let unescaped = quoted.replace("\"\"", "__");
                unescaped.find('"').filter(|length| *length > 0)? + 2
            }
            None => rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len()),
        };
        rest = rest.get(end..).filter(|_| end > 0)?;
    }
    rest.is_empty().then_some(name)
}

/// A value as a literal. One with a NUL in it would end the statement there, so
/// it is written as an escape, which PostgreSQL refuses for what it is.
fn literal(value: &str) -> String {
    if !value.contains('\0') {
        return postrust_sql::quote_literal(value);
    }
    let escaped = value.replace('\\', "\\\\").replace('\'', "''");
    format!("E'{}'", escaped.replace('\0', "\\x00"))
}

fn castable_type(pg_type: &str) -> Option<&str> {
    if pg_type.is_empty() {
        return None;
    }

    // `character` and `bit` name themselves without their length, and casting
    // to either truncates to one -- `'10101'::bit` is `bit(1)`. A value on its
    // way into a `bit(5)` column has to arrive whole; the column enforces its
    // own length when the row is written, which is where that belongs.
    let unbounded = match pg_type {
        "character" | "bpchar" => Some("varchar"),
        "bit" => Some("varbit"),
        "character[]" | "bpchar[]" | "_bpchar" => Some("_varchar"),
        "bit[]" | "_bit" => Some("_varbit"),
        _ => None,
    };
    if unbounded.is_some() {
        return unbounded;
    }

    let is_bare_name = pg_type
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_');

    if is_bare_name {
        Some(pg_type)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inserted_counter_is_raised_per_row_and_lowered_per_conflict() {
        assert!(inserted_counter(true).contains("+ 1)::text, true) <> '0'"));
        assert!(inserted_counter(false).contains("- 1)::text, true) <> '-1'"));
    }

    #[test]
    fn castable_type_accepts_bare_type_names() {
        assert_eq!(castable_type("int4"), Some("int4"));
        assert_eq!(castable_type("timestamptz"), Some("timestamptz"));
        assert_eq!(castable_type("_text"), Some("_text"));
    }

    /// A length these types do not carry, and would truncate to if cast.
    #[test]
    fn castable_type_gives_the_unbounded_spelling_of_a_measured_type() {
        assert_eq!(castable_type("character"), Some("varchar"));
        assert_eq!(castable_type("bit"), Some("varbit"));
        assert_eq!(castable_type("_bpchar"), Some("_varchar"));
    }

    #[test]
    fn a_qualified_name_is_two_names_and_nothing_else() {
        for name in [
            "shop.kind",
            "shop.\"Kind\"",
            "\"my shop\"._mood",
            "\"a\"\"b.c\".\"d.e\"",
        ] {
            assert_eq!(qualified_name(name), Some(name));
        }
        for name in [
            "",
            "kind",
            "shop.",
            ".kind",
            "a.b.c",
            "a.b; DROP",
            "a.\"b",
            "a.\"\"",
            "a.b[]",
            "a.\"b\"c",
        ] {
            assert_eq!(qualified_name(name), None, "{name}");
        }
    }

    #[test]
    fn castable_type_rejects_unsafe_names() {
        assert_eq!(castable_type(""), None);
        assert_eq!(castable_type("character varying"), None);
        assert_eq!(castable_type("USER-DEFINED"), None);
        assert_eq!(castable_type("int4; DROP TABLE users"), None);
    }

    /// Build the SQL for the single root filter in `query`.
    fn filter_sql_for(query: &str, pg_type: &str) -> (String, Vec<String>) {
        let params = crate::api_request::parse_query_params(query, false).unwrap();
        let frag = QueryBuilder::filter_sql(&params.filters_root[0], pg_type).unwrap();
        let bound = frag
            .params()
            .iter()
            .map(|p| format!("{:?}", p))
            .collect::<Vec<_>>();
        (frag.sql().to_string(), bound)
    }

    #[test]
    fn quantified_comparison_binds_an_array() {
        let (sql, params) = filter_sql_for("id=eq(any).{1,2,3}", "int4");
        assert!(sql.contains("= ANY("), "got {sql}");
        assert!(sql.contains("int4[]"), "got {sql}");
        assert_eq!(params.len(), 1);
        assert!(params[0].contains("{1,2,3}"), "got {:?}", params[0]);
    }

    #[test]
    fn a_tree_is_matched_with_a_pattern_whatever_its_schema() {
        for name in ["ltree", "public.ltree", "\"My\".ltree"] {
            let (sql, params) = filter_sql_for("path=match.*.Science", name);
            assert!(sql.ends_with("\"path\" ~ '*.Science'"), "got {sql}");
            assert!(params.is_empty(), "got {params:?}");
        }
    }

    #[test]
    fn quantified_all_renders_all() {
        let (sql, _) = filter_sql_for("id=lt(all).{4,5}", "int4");
        assert!(sql.contains("< ALL("), "got {sql}");
    }

    #[test]
    fn quantified_like_maps_the_wildcard_inside_the_array() {
        let (sql, params) = filter_sql_for("name=like(any).{foo*,*bar}", "text");
        assert!(sql.contains("ANY('{foo%,%bar}')"), "got {sql}");
        assert!(params.is_empty(), "got {params:?}");
    }

    /// A `like` operand is an untyped literal, as PostgREST writes it: no
    /// parameter, no cast to the column's type.
    #[test]
    fn like_operands_are_untyped_literals() {
        let (sql, params) = filter_sql_for("name=ilike.it's*$1", "integer");
        assert!(sql.contains("ILIKE 'it''s%$1'"), "got {sql}");
        assert!(!sql.contains("::"), "got {sql}");
        assert!(params.is_empty(), "got {params:?}");

        let (sql, params) = filter_sql_for("name=not.like.a\\b", "text");
        assert!(sql.contains("LIKE E'a\\\\b'"), "got {sql}");
        assert!(params.is_empty());

        // Other operators still bind.
        let (_, params) = filter_sql_for("name=eq.x", "text");
        assert_eq!(params.len(), 1);
    }

    /// A cast to a type the row converter cannot read is rendered by the
    /// database; one it can read is left alone.
    #[test]
    fn a_cast_to_an_unreadable_type_is_rendered_as_json() {
        let render = |cast: &str| {
            let mut field = CoercibleSelectField::simple("nums", "integer");
            field.cast = Some(cast.to_string());
            QueryBuilder::build_select_field(&field, "lists")
                .unwrap()
                .sql()
                .to_string()
        };
        assert_eq!(render("_int4"), "to_jsonb(\"nums\"::_int4) AS \"nums\"");
        assert_eq!(render("int4[]"), "to_jsonb(\"nums\"::int4[]) AS \"nums\"");
        assert_eq!(render("int"), "\"nums\"::int");
        assert_eq!(render("text"), "\"nums\"::text");
    }

    #[test]
    fn array_column_is_not_double_arrayed() {
        // An array-typed column already compares element-wise, so the cast is
        // left alone rather than becoming `_text[]`.
        let (sql, _) = filter_sql_for("tags=eq(any).{a,b}", "_text");
        assert!(sql.contains("= ANY("), "got {sql}");
        assert!(!sql.contains("_text[]"), "got {sql}");
    }
}
