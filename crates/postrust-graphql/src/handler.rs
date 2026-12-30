//! Axum handler for the /graphql endpoint.
//!
//! Provides GraphQL request handling using async-graphql with dynamic schema
//! generation from the PostgreSQL schema cache.

use crate::context::GraphQLContext;
use crate::error::GraphQLError;
use crate::schema::object::TableObjectType;
use crate::schema::relationship::RelationshipField;
use crate::schema::{build_schema, FederationEntity, GeneratedSchema, MutationType, SchemaConfig};
use crate::subscription::{
    generate_subscription_fields, NotifyBroker, SubscriptionField as SubField,
};
use async_graphql::dynamic::*;
use async_graphql::extensions::{
    Extension, ExtensionContext, ExtensionFactory, NextResolve, ResolveInfo,
};
use async_graphql::parser::types::{FragmentDefinition, Selection, SelectionSet, TypeCondition};
use async_graphql::{Name, Positioned, SelectionField, ServerResult, Value};
use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::extract::State;
use axum::response::IntoResponse;
use postrust_core::schema_cache::SchemaCache;
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info, trace};

/// GraphQL execution state shared across requests.
pub struct GraphQLState {
    /// Database connection pool
    pub pool: PgPool,
    /// Schema cache
    pub schema_cache: Arc<SchemaCache>,
    /// Generated GraphQL schema
    pub generated_schema: GeneratedSchema,
    /// async-graphql Schema (built dynamically)
    ///
    /// The unrestricted one: what an administrator is answered from, and what
    /// every caller is answered from on a server with no permission document.
    pub schema: Schema,
    /// One schema per role the permission document names.
    ///
    /// Hasura builds a schema per role because a permission is a statement
    /// about what exists, not about what is allowed: a role with no `select`
    /// on a table has no field to name, and naming one is a validation failure
    /// rather than a denial. Each is built from a schema cache already reduced
    /// to what that role may see.
    ///
    /// Built at startup rather than on first use, so a permission document
    /// that cannot be built fails while someone is watching rather than on the
    /// first request from whichever role it broke.
    ///
    /// Keyed by the role and by whether the caller asked for what only a
    /// backend may name -- which is a second schema rather than a check,
    /// because `backend_only` decides whether a field exists.
    pub role_schemas: HashMap<(String, bool), Schema>,
    /// What a role the document never names is answered from.
    ///
    /// Not a refusal. To Hasura an unrecognised role is a role with nothing
    /// granted, so it gets a schema with nothing in it -- and a request is
    /// answered `field 'user' not found in type: 'query_root'`, or `no
    /// mutations exist` where there is no mutation root at all, rather than
    /// with a complaint about the role. `address_permission_error` sends
    /// `X-Hasura-Role: merchant`, which no permission mentions, and expects
    /// exactly that.
    ///
    /// One schema for every such role rather than one each: they are all the
    /// same schema, since what they were granted is the same nothing.
    pub ungranted_schema: Option<Schema>,
    /// The schemas of database roles that may do less than the ones above
    /// say. See [`GraphQLState::schema_for_caller`].
    granted_schemas: crate::grants::GrantedSchemas,
    /// Schema configuration
    pub config: SchemaConfig,
    /// Subscription fields
    pub subscription_fields: Vec<SubField>,
    /// Notification broker for subscriptions
    pub broker: Arc<RwLock<Option<NotifyBroker>>>,
    /// The pool to listen on, where it is not `pool`.
    listen_pool: Option<PgPool>,
}

/// async-graphql's dynamic resolver requires every union value to carry a
/// concrete type, including `null`. A typed null is then treated as an object,
/// though, so its non-null fields fail. Convert only the library's error for a
/// bare null `_Entity` list member back into the nullable member the schema
/// declares.
struct NullableFederationEntity;

impl ExtensionFactory for NullableFederationEntity {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(Self)
    }
}

#[async_graphql::async_trait::async_trait]
impl Extension for NullableFederationEntity {
    async fn resolve(
        &self,
        ctx: &ExtensionContext<'_>,
        info: ResolveInfo<'_>,
        next: NextResolve<'_>,
    ) -> ServerResult<Option<Value>> {
        // IMPORTANT: async-graphql 7.0.17 invokes this hook for every field and
        // every list member, not only `_entities`. That leaves one boxed
        // extension future per call, so do not copy this pattern for other
        // field-specific behaviour. Its dynamic API cannot represent a bare
        // nullable union member: an untyped null is rejected and a typed null
        // is resolved as an object. Until that changes upstream, keep the
        // successful path to the one required `next.run`; in particular,
        // defer all string comparisons until the union error has occurred.
        let parent_type = info.parent_type;
        let return_type = info.return_type;
        match next.run(ctx, info).await {
            Err(error)
                if error.message
                    == "internal: invalid value for union \"_Entity\", expected \"FieldValue::WithType\""
                    && parent_type == "[_Entity]"
                    && return_type == "_Entity" =>
            {
                Ok(Some(Value::Null))
            }
            result => result,
        }
    }
}

/// Answers `null` for a subscription to one row that is not there.
///
/// See where a live query is read: the absence is noted on the request's
/// context, and the response the library made of it -- an error -- is
/// replaced by the answer it stands for. This is the hook around a whole
/// response, run once for each, and not the one around every field.
struct AbsentRow;

impl ExtensionFactory for AbsentRow {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(Self)
    }
}

#[async_graphql::async_trait::async_trait]
impl Extension for AbsentRow {
    async fn execute(
        &self,
        ctx: &ExtensionContext<'_>,
        operation_name: Option<&str>,
        next: async_graphql::extensions::NextExecute<'_>,
    ) -> async_graphql::Response {
        let response = next.run(ctx, operation_name).await;
        let absent = ctx
            .data_opt::<GraphQLContext>()
            .and_then(|gql_ctx| gql_ctx.absent_row.lock().ok()?.take());
        match absent {
            Some(key) => {
                let mut data = async_graphql::indexmap::IndexMap::new();
                data.insert(async_graphql::Name::new(key), Value::Null);
                async_graphql::Response::new(Value::Object(data))
            }
            None => response,
        }
    }
}

/// Build one schema for each role the permission document names.
///
/// Each is built from a cache reduced to what that role may see, so nothing in
/// the builders needs to know a permission exists -- a table this role cannot
/// read is one the code generating root fields cannot see either. See
/// [`crate::role`] for why the filtering is done there rather than threaded
/// through.
///
/// Empty when the document carries no permissions, which is what leaves an
/// unconfigured server building exactly the one schema it always did.
fn build_role_schemas(
    schema_cache: &Arc<SchemaCache>,
    config: &SchemaConfig,
) -> Result<HashMap<(String, bool), Schema>, GraphQLError> {
    if !config.names.has_permissions() {
        return Ok(HashMap::new());
    }

    let mut schemas = HashMap::new();
    for role in config.names.roles() {
        // An administrator is not a role with permissions; it is the caller
        // the permissions do not apply to. Building it a restricted schema
        // would take the bypass away.
        if role == postrust_auth::hasura::ADMIN_ROLE {
            continue;
        }

        // A second schema only where the role has something a backend alone
        // may name. Otherwise the one schema answers both, since there is
        // nothing for the flag to hide.
        let variants: &[bool] = match crate::role::has_backend_only(&config.names, role) {
            true => &[false, true],
            false => &[false],
        };

        for &backend in variants {
            let view = Arc::new(crate::role::cache_for_role(
                schema_cache,
                &config.names,
                role,
                backend,
            ));
            let mut role_config = config.clone();
            role_config.role = Some(role.to_string());
            // The resolvers read the document again when they run, so what is
            // a backend's alone is taken out of the copy this schema carries
            // and not only out of its fields: an insert that overwrites on
            // conflict asks the update permission, with no update field in
            // sight.
            if !backend {
                role_config.names = config.names.without_backend_only(role);
            }

            let generated = build_schema(&view, &role_config);
            // A live query mirrors this role's own query root and re-reads
            // through the same resolvers, so the permissions that narrow a
            // query narrow every answer of a subscription too.
            let subscription_fields = role_config
                .enable_subscriptions
                .then(|| generate_subscription_fields(&view, &generated));
            let built = build_dynamic_schema(
                &generated,
                &view,
                subscription_fields.as_deref(),
                role_config.max_rows,
                Arc::new(role_config.names.clone()),
                role_config.subscription_refresh(),
                Some(role),
                &role_config.extensions.0,
            );

            match built {
                Ok(schema) => {
                    schemas.insert((role.to_string(), backend), schema);
                }
                // One role's permissions being unbuildable is not a reason for
                // every other role to lose its API, which is what returning here
                // would mean -- the caller serves no GraphQL at all on an error.
                // The role is left without a schema instead, which the request
                // path already reads as a refusal: it fails closed, loudly, and
                // alone.
                Err(e) => tracing::error!(
                    "GraphQL schema for role \"{}\" could not be built, so that role \
                     is answered from the schema of a role with nothing granted: {}",
                    role,
                    e
                ),
            }
        }
    }

    tracing::info!("GraphQL schemas built for {} roles", schemas.len());
    Ok(schemas)
}

/// The schema a role the document never names is answered from.
///
/// Built the same way every other role's is, from a cache reduced by a role
/// nothing was granted to -- which leaves no tables, so it is the same schema
/// whatever the unrecognised role is called. `None` where there is no
/// permission document, since then no role is unrecognised.
fn build_ungranted_schema(
    schema_cache: &Arc<SchemaCache>,
    config: &SchemaConfig,
) -> Option<Schema> {
    if !config.names.has_permissions() {
        return None;
    }
    // A name no permission can carry: `roles()` reads them out of the
    // document, and this one is not a role anybody wrote down.
    const NOBODY: &str = "\u{0}ungranted";
    let view = Arc::new(crate::role::cache_for_role(
        schema_cache,
        &config.names,
        NOBODY,
        false,
    ));
    let mut role_config = config.clone();
    role_config.role = Some(NOBODY.to_string());
    let generated = build_schema(&view, &role_config);
    build_dynamic_schema(
        &generated,
        &view,
        None,
        role_config.max_rows,
        Arc::new(role_config.names.clone()),
        role_config.subscription_refresh(),
        Some(NOBODY),
        // Nothing: a role nobody named was granted nothing, by anyone.
        &[],
    )
    .map_err(|e| {
        tracing::error!(
            "the schema for a role with nothing granted could not be built,              so such a role is refused instead: {}",
            e
        )
    })
    .ok()
}

/// The cache the unrestricted schema is built from: all of it, or only the
/// tables the document names where the configuration asks for that.
fn unrestricted_view<'a>(
    cache: &'a SchemaCache,
    config: &SchemaConfig,
) -> std::borrow::Cow<'a, SchemaCache> {
    match config.tracked_only {
        true => std::borrow::Cow::Owned(crate::role::tracked(cache, &config.names)),
        false => std::borrow::Cow::Borrowed(cache),
    }
}

impl GraphQLState {
    /// Create new GraphQL state from schema cache.
    pub fn new(
        pool: PgPool,
        schema_cache: Arc<SchemaCache>,
        config: SchemaConfig,
    ) -> Result<Self, GraphQLError> {
        let schema_cache = with_something_in_every_table(schema_cache);
        let schema_cache = crate::schema::with_session_arguments(schema_cache, &config.names);
        let unrestricted = unrestricted_view(&schema_cache, &config);
        let generated_schema = build_schema(&unrestricted, &config);
        let subscription_fields = if config.enable_subscriptions {
            generate_subscription_fields(&unrestricted, &generated_schema)
        } else {
            Vec::new()
        };
        let schema = build_dynamic_schema(
            &generated_schema,
            &unrestricted,
            if config.enable_subscriptions {
                Some(subscription_fields.as_slice())
            } else {
                None
            },
            config.max_rows,
            Arc::new(config.names.clone()),
            config.subscription_refresh(),
            None,
            &config.extensions.0,
        )?;

        crate::grants::warn_of_ungrantable(&schema_cache, &config.names);
        let role_schemas = build_role_schemas(&schema_cache, &config)?;
        let ungranted_schema = build_ungranted_schema(&schema_cache, &config);

        Ok(Self {
            pool: pool.clone(),
            schema_cache,
            generated_schema,
            schema,
            role_schemas,
            ungranted_schema,
            granted_schemas: Default::default(),
            config,
            subscription_fields,
            broker: Arc::new(RwLock::new(None)),
            listen_pool: None,
        })
    }

    /// Listen for notifications on `pool` rather than the one queries use,
    /// holding at most one connection of it.
    ///
    /// For a server whose queries go through a pooler in transaction mode,
    /// where a `LISTEN` hears nothing. Call it before
    /// [`init_subscriptions`](Self::init_subscriptions).
    pub fn listen_on(mut self, pool: PgPool) -> Self {
        self.listen_pool = Some(pool);
        self
    }

    /// Which schema answers for a caller speaking as `role`, whose requests
    /// run as the database role `database_role`.
    ///
    /// [`schema_for`](Self::schema_for), narrowed to what PostgreSQL lets that
    /// role do: a column it has no SELECT on is not in its types, one it may
    /// not write is not in its inputs, and a table it may do nothing with is
    /// not there. The queries such a schema makes list the columns the role
    /// has, where the others read rows whole -- which a role granted some of a
    /// table's columns may not do.
    ///
    /// Not for an administrator, who is answered from the schema that has
    /// everything whichever role it runs as, and is refused by the database
    /// where that role may not.
    ///
    /// Built on the first request that needs it and kept, one for each
    /// distinct set of grants: every role the connection can become is too
    /// many to build at start-up, and most are the same or need none, being
    /// short of nothing.
    pub fn schema_for_caller(
        &self,
        role: Option<&str>,
        database_role: &str,
        backend: bool,
    ) -> Option<Schema> {
        let served = self.schema_for(role, backend)?;
        if role == Some(postrust_auth::hasura::ADMIN_ROLE) {
            return Some(served.clone());
        }
        let documented = self.config.names.has_permissions();
        // A role the document grants nothing has nothing to narrow.
        if documented
            && !role.is_some_and(|role| self.role_schemas.contains_key(&(role.to_string(), false)))
        {
            return Some(served.clone());
        }
        let Some(grants) = self
            .granted_schemas
            .grants(&self.schema_cache, database_role)
        else {
            return Some(served.clone());
        };
        // Without a document a Hasura role decides nothing, and is a name the
        // caller chose: not one to keep a schema under.
        let role = role.filter(|_| documented);
        // The flag matters only where it hides something; see
        // `build_role_schemas`.
        let backend = backend
            && role.is_some_and(|role| crate::role::has_backend_only(&self.config.names, role));
        let build = |grants| self.build_granted_schema(role, database_role, backend, grants);
        self.granted_schemas.schema(role, backend, grants, build)
    }

    /// Build the schema of one role as a database role may use it. `None`, and
    /// an error logged, where it cannot be: the caller is then refused rather
    /// than answered from a schema that says more.
    fn build_granted_schema(
        &self,
        role: Option<&str>,
        database_role: &str,
        backend: bool,
        grants: Arc<crate::grants::DatabaseGrants>,
    ) -> Option<Schema> {
        let mut config = self.config.clone();
        config.role = role.map(str::to_string);
        config.names.database = Some(grants);
        if let Some(role) = role {
            crate::grants::warn_of_shortfall(
                &self.schema_cache,
                &config.names,
                role,
                database_role,
            );
        }
        let tracked = match role {
            Some(_) => std::borrow::Cow::Borrowed(self.schema_cache.as_ref()),
            None => unrestricted_view(&self.schema_cache, &config),
        };
        let mut view = crate::grants::cache_for_database(&tracked, &config.names);
        if let Some(role) = role {
            view = crate::role::cache_for_role(&view, &config.names, role, backend);
            // See `build_role_schemas`.
            if !backend {
                config.names = config.names.without_backend_only(role);
            }
        }
        let generated = build_schema(&view, &config);
        let subscription_fields = config
            .enable_subscriptions
            .then(|| generate_subscription_fields(&view, &generated));
        build_dynamic_schema(
            &generated,
            &view,
            subscription_fields.as_deref(),
            config.max_rows,
            Arc::new(config.names.clone()),
            config.subscription_refresh(),
            role,
            &config.extensions.0,
        )
        .map_err(|e| {
            tracing::error!(
                "the GraphQL schema of the database role \"{}\"{} could not be built, so its \
                 requests are refused: {}",
                database_role,
                role.map(|role| format!(" as \"{role}\""))
                    .unwrap_or_default(),
                e
            )
        })
        .ok()
    }

    /// Which schema answers for a caller speaking as this role.
    ///
    /// A role the document does not name is answered from the schema with
    /// nothing in it, which is Hasura's reading: an unrecognised role is a
    /// role that was granted nothing, not an error. Two things are
    /// deliberately not that: a server with no permission document answers
    /// everyone from the unrestricted schema, and an administrator is answered
    /// from it too -- permissions are rules for everyone else.
    ///
    /// A caller with no Hasura role (`None`) is not an administrator: while a
    /// document is in force it is answered from the empty schema.
    ///
    /// `None` only where the empty schema itself could not be built, which the
    /// caller still turns into a refusal.
    pub fn schema_for(&self, role: Option<&str>, backend: bool) -> Option<&Schema> {
        if !self.config.names.has_permissions() {
            return Some(&self.schema);
        }
        match role {
            Some(postrust_auth::hasura::ADMIN_ROLE) => Some(&self.schema),
            // No Hasura role while a document is in force: a caller the
            // document granted nothing, never an administrator. Treating it
            // as unrestricted let a PostgREST-shaped token, or no token at
            // all, read and write past every permission.
            None => self.ungranted_schema.as_ref(),
            Some(role) => self
                .role_schemas
                .get(&(role.to_string(), backend))
                // A role with nothing backend-only has one schema, under
                // `false`, and it answers a backend caller too.
                .or_else(|| self.role_schemas.get(&(role.to_string(), false)))
                .or(self.ungranted_schema.as_ref()),
        }
    }

    /// Rebuild the schema (e.g., after schema cache refresh).
    #[allow(clippy::needless_update)]
    pub fn rebuild(&mut self) -> Result<(), GraphQLError> {
        self.granted_schemas = Default::default();
        self.role_schemas = build_role_schemas(&self.schema_cache, &self.config)?;
        self.ungranted_schema = build_ungranted_schema(&self.schema_cache, &self.config);
        let unrestricted = unrestricted_view(&self.schema_cache, &self.config);
        self.generated_schema = build_schema(&unrestricted, &self.config);
        self.subscription_fields = if self.config.enable_subscriptions {
            generate_subscription_fields(&unrestricted, &self.generated_schema)
        } else {
            Vec::new()
        };
        self.schema = build_dynamic_schema(
            &self.generated_schema,
            &unrestricted,
            if self.config.enable_subscriptions {
                Some(self.subscription_fields.as_slice())
            } else {
                None
            },
            self.config.max_rows,
            Arc::new(self.config.names.clone()),
            self.config.subscription_refresh(),
            None,
            &self.config.extensions.0,
        )?;
        Ok(())
    }

    /// Initialize the subscription broker.
    ///
    /// This should be called after creating the state to enable subscriptions.
    pub async fn init_subscriptions(&self) -> Result<(), crate::subscription::BrokerError> {
        if !self.config.enable_subscriptions {
            return Ok(());
        }

        let broker = match &self.listen_pool {
            Some(pool) => NotifyBroker::with_one_connection(pool.clone()),
            None => NotifyBroker::new(self.pool.clone()),
        };

        // Collect all channels to listen on
        let channels: Vec<String> = self
            .subscription_fields
            .iter()
            .map(|f| f.channel_name())
            .collect();

        if !channels.is_empty() {
            broker.start(channels).await?;
            info!(
                "Subscription broker started with {} channels",
                self.subscription_fields.len()
            );
        }

        // Store the broker
        let mut broker_guard = self.broker.write().await;
        *broker_guard = Some(broker);

        Ok(())
    }

    /// Stop the subscription broker.
    pub async fn stop_subscriptions(&self) {
        let broker_guard = self.broker.read().await;
        if let Some(broker) = broker_guard.as_ref() {
            broker.stop().await;
        }
    }

    /// Serve subscriptions on this state from `previous`'s broker, listening
    /// on whatever channels this schema adds.
    ///
    /// For a schema rebuilt under a running server. The broker carries over
    /// rather than being replaced, so a subscription opened on the previous
    /// schema keeps receiving notifications. With no broker yet -- start-up
    /// could not connect one, or there was no previous state -- one is
    /// started as `init_subscriptions` would.
    pub async fn continue_subscriptions(
        &mut self,
        previous: Option<&GraphQLState>,
    ) -> Result<(), crate::subscription::BrokerError> {
        if let Some(previous) = previous {
            self.broker = Arc::clone(&previous.broker);
        }
        if !self.config.enable_subscriptions {
            return Ok(());
        }
        if let Some(broker) = self.broker.read().await.as_ref() {
            let channels = self
                .subscription_fields
                .iter()
                .map(|f| f.channel_name())
                .collect();
            return broker.listen(channels).await;
        }
        self.init_subscriptions().await
    }

    /// Get the notification broker.
    pub async fn get_broker(&self) -> Option<Arc<RwLock<Option<NotifyBroker>>>> {
        Some(Arc::clone(&self.broker))
    }
}

/// Handle a GraphQL request.
pub async fn graphql_handler(
    State(state): State<Arc<GraphQLState>>,
    ctx: GraphQLContext,
    req: GraphQLRequest,
) -> GraphQLResponse {
    // The caller's own schema, by both of its roles. Where none could be built
    // there is nothing to answer it from.
    let role = ctx.hasura_role.as_deref();
    let Some(schema) = state.schema_for_caller(role, ctx.role(), false) else {
        return async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(
            "there is no schema for this role",
            None,
        )])
        .into();
    };
    let request = req
        .into_inner()
        .data(ctx)
        .data(state.pool.clone())
        .data(Arc::clone(&state.broker));
    schema.execute(request).await.into()
}

/// Handle GraphQL WebSocket subscription upgrade.
///
/// This should be called with a WebSocket upgrade request to enable
/// GraphQL subscriptions over WebSocket.
///
/// It authenticates nothing: no caller identity, session or JWT claims reach
/// the operations it runs. `postrust-server` serves its WebSocket routes with
/// its own handler, which settles the identity from `connection_init` exactly
/// as an HTTP request's is settled; an embedder needing the same must insert a
/// [`GraphQLContext`] per operation itself.
pub async fn graphql_ws_handler(
    State(state): State<Arc<GraphQLState>>,
    protocol: async_graphql_axum::GraphQLProtocol,
    ws: axum::extract::WebSocketUpgrade,
) -> impl IntoResponse {
    let schema = state.schema.clone();
    let pool = state.pool.clone();
    let broker = Arc::clone(&state.broker);

    ws.protocols(["graphql-transport-ws", "graphql-ws"])
        .on_upgrade(move |socket| async move {
            let mut data = async_graphql::Data::default();
            data.insert(pool);
            data.insert(broker);

            async_graphql_axum::GraphQLWebSocket::new(socket, schema, protocol)
                .with_data(data)
                .serve()
                .await
        })
}

/// Handle GraphQL playground request.
pub async fn graphql_playground() -> impl axum::response::IntoResponse {
    axum::response::Html(async_graphql::http::playground_source(
        async_graphql::http::GraphQLPlaygroundConfig::new("/graphql")
            .subscription_endpoint("/graphql/ws"),
    ))
}

/// The column a field name refers to.
///
/// The name itself, unless the table exposes that column under another one.
/// Every path from a request to SQL goes through here: a renamed column is a
/// name in the schema and in nothing else, so the translation has to happen at
/// each boundary rather than once.
fn column_for<'a>(
    names: &'a crate::names::NameOverrides,
    schema: &str,
    table: &str,
    field: &'a str,
) -> &'a str {
    names.column_source(schema, table, field).unwrap_or(field)
}

/// The same, given the table itself.
fn table_column_for<'a>(
    names: &'a crate::names::NameOverrides,
    table: &postrust_core::schema_cache::Table,
    field: &'a str,
) -> &'a str {
    column_for(names, &table.schema, &table.name, field)
}

/// A table's columns, less any the database does not let this schema's role
/// read. The cache a resolver holds is everybody's, so whatever reads "every
/// column" of one asks here which those are.
fn readable_columns<'a>(
    table: &'a postrust_core::schema_cache::Table,
    names: &'a crate::names::NameOverrides,
) -> impl Iterator<Item = &'a postrust_core::schema_cache::Column> {
    table.columns.values().filter(|column| {
        names.database_allows(
            &table.schema,
            &table.name,
            crate::role::Verb::Select,
            &column.name,
        )
    })
}

/// The row a write answers with, as JSON: [`row_json`] of the written row, or
/// of the columns of it that may be read, since `RETURNING` reads what it
/// names as a query does. Where that is none, the row is still counted.
fn written_row_json(
    names: &crate::names::NameOverrides,
    schema_name: &str,
    table_name: &str,
    row: &str,
    column_types: &HashMap<String, String>,
) -> String {
    let Some(listed) = names.listed_columns(schema_name, table_name) else {
        return row_json(row, column_types);
    };
    if listed.is_empty() {
        return "'{}'::json".to_string();
    }
    let columns: Vec<String> = listed
        .iter()
        .map(|column| format!("{}.{}", row, postrust_sql::escape_ident(column)))
        .collect();
    let types = column_types
        .iter()
        .filter(|(column, _)| listed.contains(*column))
        .map(|(column, pg_type)| (column.clone(), pg_type.clone()))
        .collect();
    format!(
        "(SELECT {} FROM (SELECT {}) AS pgrst_written)",
        row_json("pgrst_written", &types),
        columns.join(", ")
    )
}

/// The select list that renames a table's columns to the fields they are
/// exposed as, or `None` where nothing is renamed.
///
/// Applied to a projection over the table rather than to the table itself, so
/// the row a computed field or a computed relationship is passed stays the
/// table's own composite -- `cannot cast type record to author` is what
/// happens when it does not.
fn rename_projection(
    table: &postrust_core::schema_cache::Table,
    alias: &str,
    names: &crate::names::NameOverrides,
) -> Option<String> {
    if !names.renames_columns(&table.schema, &table.name) {
        return None;
    }
    let parts: Vec<String> = readable_columns(table, names)
        .map(|column| {
            let exposed = names
                .column(&table.schema, &table.name, &column.name)
                .unwrap_or(&column.name);
            format!(
                "{}.{} AS {}",
                postrust_sql::escape_ident(alias),
                postrust_sql::escape_ident(&column.name),
                postrust_sql::escape_ident(exposed)
            )
        })
        .collect();
    match parts.is_empty() {
        true => None,
        false => Some(parts.join(", ")),
    }
}

/// A table's column types, keyed by the names those columns are exposed under.
///
/// [`row_json`] names the shape columns it has to rewrite as GeoJSON, and it
/// names them in whatever the projection called them. Over a renamed
/// projection that is the field name, not the column's.
fn exposed_column_types(
    table: &postrust_core::schema_cache::Table,
    names: &crate::names::NameOverrides,
) -> HashMap<String, String> {
    readable_columns(table, names)
        .map(|column| {
            let exposed = names
                .column(&table.schema, &table.name, &column.name)
                .unwrap_or(&column.name);
            (exposed.to_string(), column.nominal_type.clone())
        })
        .collect()
}

/// The type a value is written as, which keeps the list an array column is.
///
/// Not the leaf scalar: `c34_text_array` is a `text[]`, and a client sending
/// `$textArray: [String]` into it was refused for offering a list where the
/// input said `String`. Every write is optional, so nothing here is non-null.
fn write_type_ref(graphql_type: &crate::types::GraphQLType) -> TypeRef {
    match graphql_type {
        crate::types::GraphQLType::List(inner) => TypeRef::named_list(leaf_scalar_name(inner)),
        other => TypeRef::named(leaf_scalar_name(other)),
    }
}

/// The scalar at the bottom of a type, past any list wrapping.
fn leaf_scalar_name(graphql_type: &crate::types::GraphQLType) -> String {
    match graphql_type {
        crate::types::GraphQLType::List(inner) => leaf_scalar_name(inner),
        other => other.to_string(),
    }
}

/// What makes an extension's [`rows_field`](crate::extension::SchemaExtender::rows_field):
/// a field of the table's row type, answered by the table's own list reader
/// with one more condition on it.
fn rows_lookup(
    generated: &GeneratedSchema,
    max_rows: Option<i64>,
    names: Arc<crate::names::NameOverrides>,
    role: Option<&str>,
) -> crate::extension::RowsLookup {
    use crate::extension::Rows;

    /// What is known of one table that has rows to give in this schema.
    struct Readable {
        spec: Arc<QueryFieldSpec>,
        /// The row type, and the name its argument types are made from.
        row_type: String,
        local_type_name: String,
        /// The columns this schema lets be read, each with a type a value
        /// can be cast to to be compared with it.
        readable: HashMap<String, String>,
        /// What answers an aggregate of the rows, where this schema has the
        /// types of one: a role is given leave to aggregate apart from its
        /// leave to read.
        aggregate: Option<Arc<AggregateSpec>>,
    }

    let relationships = Arc::new(generated.relationship_fields.clone());
    let mut tables: HashMap<(String, String), Readable> = HashMap::new();
    for field in &generated.query_fields {
        // The list field is the one read; a table with no row type for this
        // role has none worth the name.
        if field.is_by_pk || !field.rows {
            continue;
        }
        let Some(object) = generated.object_types.values().find(|object| {
            !object.fields.is_empty()
                && object.table.schema == field.schema_name
                && object.table.name == field.table_name
        }) else {
            continue;
        };
        let mut readable = HashMap::new();
        for column in object.table.columns.keys() {
            let exposed = names
                .column(&field.schema_name, &field.table_name, column)
                .unwrap_or(column);
            if object.fields.iter().any(|f| f.name == exposed) {
                let castable = object
                    .table
                    .get_column(column)
                    .map(|column| column.nominal_type.clone())
                    .unwrap_or_else(|| "text".to_string());
                readable.insert(column.to_string(), castable);
            }
        }
        let spec = Arc::new(QueryFieldSpec {
            schema_name: field.schema_name.clone(),
            table_name: field.table_name.clone(),
            type_name: field.type_name.clone(),
            is_by_pk: false,
            pk_columns: field.pk_columns.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: None,
        });
        tables.insert(
            (field.schema_name.clone(), field.table_name.clone()),
            Readable {
                spec,
                row_type: field
                    .return_type
                    .trim_matches(|c| c == '[' || c == ']' || c == '!')
                    .to_string(),
                local_type_name: field.local_type_name.clone(),
                readable,
                aggregate: field.aggregates.then(|| {
                    Arc::new(AggregateSpec {
                        schema_name: field.schema_name.clone(),
                        table_name: field.table_name.clone(),
                        type_name: field.type_name.clone(),
                        max_rows,
                        relationships: Arc::clone(&relationships),
                        names: Arc::clone(&names),
                        call: None,
                    })
                }),
            },
        );
    }
    let unrestricted = role.is_none() && !names.is_granted();

    Arc::new(move |schema, table, name, rows, columns, key| {
        let Some(found) = tables.get(&(schema.to_string(), table.to_string())) else {
            // Only the unrestricted schema can tell a table nobody may read
            // from one that is not there; it is always built.
            return match unrestricted {
                true => Err(format!(
                    "the field \"{name}\" reads \"{schema}.{table}\", which this schema has no \
                     rows of"
                )),
                false => Ok(None),
            };
        };
        if columns.is_empty() {
            return Err(format!(
                "the field \"{name}\" joins \"{schema}.{table}\" on no column, which is every row"
            ));
        }
        let mut on = Vec::with_capacity(columns.len());
        for column in columns {
            match found.readable.get(column) {
                Some(castable) => on.push((column.clone(), castable.clone())),
                // A role's view of a table has no column the role may not
                // read, so only the unrestricted schema can call one missing.
                None if unrestricted => {
                    return Err(format!(
                        "the field \"{name}\" joins \"{schema}.{table}\" on \"{column}\", which \
                         it has no such column to read"
                    ));
                }
                None => return Ok(None),
            }
        }

        let on = Arc::new(on);
        // What tells this field from every other, for those that wait
        // together to be of one query.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let many = rows == Rows::Many;
        // Withheld by absence, as the table's own aggregate root is.
        let aggregate = match (rows, &found.aggregate) {
            (Rows::Aggregate, None) => return Ok(None),
            (Rows::Aggregate, Some(aggregate)) => Some(Arc::clone(aggregate)),
            _ => None,
        };
        let ty = match (&aggregate, many) {
            (Some(_), _) => TypeRef::named(crate::schema::aggregate::aggregate_type_name(
                &found.local_type_name,
            )),
            (None, true) => TypeRef::named_nn_list_nn(&found.row_type),
            (None, false) => TypeRef::named(&found.row_type),
        };
        let with_arguments = many || aggregate.is_some();
        let spec = Arc::clone(&found.spec);
        let field = Field::new(name, ty, move |ctx| {
            let (spec, key, on) = (Arc::clone(&spec), Arc::clone(&key), Arc::clone(&on));
            let aggregate = aggregate.clone();
            FieldFuture::new(async move {
                let nothing = || match many {
                    true => Some(FieldValue::list(Vec::<FieldValue>::new())),
                    false => None,
                };
                let values = key(&ctx).map_err(async_graphql::Error::new)?;
                let Some(values) = values else {
                    return Ok(nothing());
                };
                // A null equals nothing, in SQL and in Hasura's joins; and a
                // key of the wrong length is a mistake that must not become
                // a wider question than was meant.
                if values.len() != on.len() {
                    return Err(async_graphql::Error::new(format!(
                        "a join on {} columns was given {} values",
                        on.len(),
                        values.len()
                    )));
                }
                if values.iter().any(serde_json::Value::is_null) {
                    return Ok(nothing());
                }
                // Refused here, for this object alone: in the query it would
                // be read as something other than one value.
                if values
                    .iter()
                    .any(|value| value.is_array() || value.is_object())
                {
                    return Err(async_graphql::Error::new(
                        "a join was given a list or an object where one value belongs",
                    ));
                }

                // With every other object this selection is resolved on: one
                // query for them all. See `crate::joined`.
                let gql_ctx = ctx.data::<GraphQLContext>()?;
                let at = ctx.ctx.item.pos;
                let joined = gql_ctx.joins.join((id, at.line, at.column), values);
                let keys = joined.closed.await;
                let read = joined
                    .rows
                    .get_or_init(|| async {
                        let mut all = Vec::with_capacity(keys.len());
                        // In parts, so that no one statement is without end.
                        for part in keys.chunks(JOINED_AT_ONCE) {
                            let join = Joined {
                                on: on.as_slice(),
                                keys: part,
                                one: !many,
                            };
                            match &aggregate {
                                None => all.extend(
                                    query_rows_joined(&ctx, &spec, Some(join), None).await?.1,
                                ),
                                // Kept as the one thing each key has.
                                Some(aggregate) => {
                                    for value in
                                        aggregate_values(&ctx, aggregate, Some(join)).await?
                                    {
                                        all.push(vec![value.into_json().map_err(|e| {
                                            async_graphql::Error::new(e.to_string())
                                        })?]);
                                    }
                                }
                            }
                        }
                        Ok(Arc::new(all))
                    })
                    .await;
                let rows = match read {
                    Ok(rows) => rows.get(joined.at).cloned().unwrap_or_default(),
                    Err(e) => return Err(e.clone()),
                };
                if aggregate.is_some() {
                    return Ok(rows
                        .into_iter()
                        .next()
                        .map(|value| FieldValue::value(json_to_value(value))));
                }
                Ok(rows_as_field_value(rows, !many))
            })
        });
        Ok(Some(match with_arguments {
            true => with_row_arguments(field, &found.local_type_name),
            false => field,
        }))
    })
}

/// The root fields and the type names a built schema has, read from its SDL.
fn taken_names(schema: &Schema, federation: bool) -> Result<crate::extension::Taken, GraphQLError> {
    use async_graphql::parser::types::{TypeKind, TypeSystemDefinition};

    let (query_root, mutation_root, subscription_root) = match federation {
        true => ("Query", "Mutation", "Subscription"),
        false => ("query_root", "mutation_root", "subscription_root"),
    };
    let document = async_graphql::parser::parse_schema(schema.sdl())
        .map_err(|e| GraphQLError::SchemaError(format!("the schema's own SDL: {e}")))?;
    let mut taken = crate::extension::Taken {
        query: HashSet::new(),
        mutation: HashSet::new(),
        subscription: HashSet::new(),
        types: HashSet::new(),
    };
    for definition in document.definitions {
        let TypeSystemDefinition::Type(definition) = definition else {
            continue;
        };
        let definition = definition.node;
        let name = definition.name.node.to_string();
        if let TypeKind::Object(object) = &definition.kind {
            let fields = object.fields.iter().map(|f| f.node.name.node.to_string());
            if name == query_root {
                taken.query.extend(fields);
            } else if name == mutation_root {
                taken.mutation.extend(fields);
            } else if name == subscription_root {
                taken.subscription.extend(fields);
            }
        }
        taken.types.insert(name);
    }
    // Built in, so not in the SDL, and not anybody's to register again.
    for scalar in ["Int", "Float", "String", "Boolean", "ID"] {
        taken.types.insert(scalar.to_string());
    }
    Ok(taken)
}

/// Build the dynamic async-graphql schema from our generated schema.
// One more argument than clippy likes: each is a different thing the schema is
// made from, and a struct for one call shape would only move the list.
#[allow(clippy::too_many_arguments)]
fn build_dynamic_schema(
    generated: &GeneratedSchema,
    _schema_cache: &SchemaCache,
    subscription_fields: Option<&[SubField]>,
    max_rows: Option<i64>,
    names: Arc<crate::names::NameOverrides>,
    subscription_refresh: std::time::Duration,
    // Whose schema this is, where it is one role's. What it decides here is
    // which columns a write may name, which is not the same question as which
    // columns may be read -- Hasura grants the two separately, and a role that
    // may set a column it cannot read is ordinary rather than exotic.
    role: Option<&str>,
    // Root fields from outside the database, for this role. Empty for the
    // schema of a role nobody named: see `crate::extension`.
    extensions: &[Arc<dyn crate::extension::SchemaExtension>],
) -> Result<Schema, GraphQLError> {
    // What the schema has before anything is added to it, so that nothing
    // added can take the name of something there. Read from the schema as it
    // is built without extensions rather than worked out beside it: the names
    // of the roots come from a dozen places, and a second list of them would
    // be wrong the day one is added. It costs building the schema twice, at
    // start-up and on a reload, and only where there are extensions.
    let extra = if extensions.is_empty() {
        crate::extension::SchemaExtender::default()
    } else {
        let plain = build_dynamic_schema(
            generated,
            _schema_cache,
            subscription_fields,
            max_rows,
            Arc::clone(&names),
            subscription_refresh,
            role,
            &[],
        )?;
        let taken = taken_names(&plain, generated.enable_federation)?;
        let rows = rows_lookup(generated, max_rows, Arc::clone(&names), role);
        crate::extension::gather(extensions, crate::extension::Scope { role }, taken, rows)
            .map_err(GraphQLError::SchemaGeneration)?
    };
    let (extra_query, extra_mutation, extra_subscription, extra_types, mut extra_tables) =
        extra.into_parts();
    // A field for a table this schema has no type for. Where the schema is a
    // role's, that is a role that cannot read the table, and it does not get
    // the field. Where it is the unrestricted one, nobody could ever be
    // answered it, which is a mistake in how the field was declared.
    let unrestricted = role.is_none() && !names.is_granted();
    if unrestricted {
        if let Some(field) = extra_tables.iter().find(|field| {
            !generated.object_types.values().any(|obj| {
                !obj.fields.is_empty()
                    && obj.table.schema == field.schema
                    && obj.table.name == field.table
            })
        }) {
            return Err(GraphQLError::SchemaGeneration(format!(
                "extension \"{}\" adds the field \"{}\" to \"{}.{}\", which this schema has no \
                 type for",
                field.owner, field.name, field.schema, field.table
            )));
        }
    }

    // Create object types for each table
    let mut object_types: HashMap<String, Object> = HashMap::new();

    // A table with no readable field gets no type at all. That is not an
    // empty table -- it is one this role may write and not read, and a GraphQL
    // object type with no fields is not a legal type. Everything that would
    // have returned it is left out with it.
    for (type_name, obj) in &generated.object_types {
        if obj.fields.is_empty() {
            continue;
        }
        let relationships = generated
            .relationship_fields
            .get(type_name)
            .map(|r| r.as_slice())
            .unwrap_or(&[]);
        // The fields extensions add to this table's rows, for this role.
        let mut added: Vec<(String, String, Field)> = Vec::new();
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut extra_tables)
            .into_iter()
            .partition(|field| obj.table.schema == field.schema && obj.table.name == field.table);
        extra_tables = others;
        for field in mine {
            let mut exposed = Vec::with_capacity(field.requires.len());
            let mut readable = true;
            for column in &field.requires {
                // A role's schema is built from the tables as that role sees
                // them, where a column it may not read is simply absent. Only
                // the unrestricted schema can tell that from a column that
                // does not exist, and it is always built.
                if obj.table.get_column(column).is_none() && !unrestricted {
                    readable = false;
                    continue;
                }
                if obj.table.get_column(column).is_none() {
                    return Err(GraphQLError::SchemaGeneration(format!(
                        "extension \"{}\" adds the field \"{}\" to \"{}.{}\", which has no \
                         column \"{}\" for it to be answered from",
                        field.owner, field.name, field.schema, field.table, column
                    )));
                }
                let name = names
                    .column(&field.schema, &field.table, column)
                    .unwrap_or(column);
                // A column this role may not read: the field is a function of
                // it, so the role does not get the field.
                readable &= obj.fields.iter().any(|f| f.name == name);
                exposed.push((column.clone(), async_graphql::Name::new(name)));
            }
            if readable {
                added.push((
                    field.owner.clone(),
                    field.name.clone(),
                    field.into_field(exposed),
                ));
            }
        }
        // A foreign key promises a row and a permission may keep it back:
        // a project whose owner this role is not shown has no owner to give
        // it. Declared non-null, that one absence failed the whole query
        // ("non-null types require a return value"), where Hasura answers
        // `owner: null`.
        let may_be_withheld = |rel: &RelationshipField| {
            let Some(role) = role else { return false };
            let target = rel.relationship.foreign_table();
            names
                .permissions(&target.schema, &target.name, role)
                .and_then(|granted| granted.select.as_ref())
                .is_some_and(|select| match &select.filter {
                    serde_json::Value::Null => false,
                    serde_json::Value::Object(filter) => !filter.is_empty(),
                    _ => true,
                })
        };
        let table_obj = create_object_type(
            obj,
            relationships,
            generated.federation_entities.get(type_name),
            added,
            &may_be_withheld,
        )
        .map_err(GraphQLError::SchemaGeneration)?;
        object_types.insert(type_name.clone(), table_obj);
    }

    // Aggregate types: every table this schema may aggregate gets them,
    // because every table has a count even when it has nothing to sum -- and
    // so does a table a role may count and not read, which is the whole of
    // what such a role was granted. One whose rows are readable needs them
    // even with its own aggregate root withheld, since relationships and
    // functions name them too; one with no rows is reached by nothing else.
    //
    // Read from the roots that were generated rather than worked out again,
    // for the reason the write inputs are: two answers to one question drift.
    // A table that may not be aggregated gets none, readable or not.
    let countable: HashSet<&str> = generated
        .query_fields
        .iter()
        .filter(|field| {
            field.aggregates && !field.is_by_pk && (field.rows || field.aggregate_exposed.any())
        })
        .map(|field| field.type_name.as_str())
        .collect();
    for (type_name, obj) in &generated.object_types {
        if !countable.contains(type_name.as_str()) {
            continue;
        }
        for aggregate_type in create_aggregate_types(&obj.local_name, obj) {
            object_types.insert(aggregate_type.type_name().to_string(), aggregate_type);
        }
    }

    // One mutation response per table that has any mutation, and only those:
    // an unreferenced type is still a type, and a read-only view would
    // otherwise contribute a response nothing can return.
    let mutable: HashMap<String, String> = generated
        .mutation_fields
        .iter()
        .filter_map(|f| {
            // The table's own name. A bulk write already answers with the
            // response type, and trimming the suffix here is what keeps
            // `<t>_mutation_response_mutation_response` from being built: the
            // set used to be carried by `insert_one` and `update_by_pk`
            // naming the bare type, so a table with only bulk writes -- which
            // is what a role that cannot read one has -- registered the wrong
            // name and left the right one missing.
            let response = f
                .return_type
                .trim_matches(|c| c == '[' || c == ']' || c == '!')
                .strip_suffix("_mutation_response")?;
            Some((response.to_string(), f.type_name.clone()))
        })
        .collect();
    for (base_name, row_type_name) in mutable {
        // Whether it has rows to give back. A write to a table this role
        // cannot read answers with `affected_rows` and nothing else -- there
        // is no row type for `returning` to be a list of.
        let returning = generated
            .object_types
            .get(&row_type_name)
            .is_some_and(|object| !object.fields.is_empty());
        object_types.insert(
            mutation_response_type_name(&base_name),
            create_mutation_response_type(&base_name, &row_type_name, returning),
        );
    }

    // Non-federated Hasura-compatible schemas use `query_root`, not `Query`.
    // Federation SDL from async-graphql does not include an operation-root
    // schema definition, so Apollo composition treats only the conventional
    // root names as root types.
    let query_root = if generated.enable_federation {
        "Query"
    } else {
        "query_root"
    };
    let mutation_root = if generated.enable_federation {
        "Mutation"
    } else {
        "mutation_root"
    };
    let subscription_root = if generated.enable_federation {
        "Subscription"
    } else {
        "subscription_root"
    };

    // Create query type. Resolvers need the relationship map to embed related
    // rows, so it is shared into each closure.
    let relationships = Arc::new(generated.relationship_fields.clone());
    // (schema, table) -> GraphQL type name. A nested insert is handed a table
    // by a relationship and has to find that table's relationships in turn,
    // and the map they live in is keyed by type name -- which is not always
    // the table's name, since a second schema prefixes it and a name may have
    // been given.
    let type_names: Arc<HashMap<(String, String), String>> = Arc::new(
        generated
            .object_types
            .iter()
            .map(|(type_name, object)| {
                (
                    (object.table.schema.clone(), object.table.name.clone()),
                    type_name.clone(),
                )
            })
            .collect(),
    );
    let query = add_function_fields(
        create_query_type(
            generated,
            query_root,
            max_rows,
            Arc::clone(&relationships),
            Arc::clone(&names),
        ),
        generated,
        false,
        max_rows,
        Arc::clone(&relationships),
        Arc::clone(&names),
    );

    // Create mutation type
    let mutation = if !generated.mutation_fields.is_empty()
        || generated.function_fields.iter().any(|f| f.volatile)
    {
        Some(add_function_fields(
            create_mutation_type(
                generated,
                mutation_root,
                Arc::clone(&relationships),
                Arc::clone(&type_names),
                Arc::clone(&names),
                max_rows,
                role,
            ),
            generated,
            true,
            max_rows,
            Arc::clone(&relationships),
            Arc::clone(&names),
        ))
    } else {
        None
    };

    // What the extensions add, already checked against what is there.
    let query = extra_query
        .into_iter()
        .fold(query, |query, field| query.field(field));
    let mutation = match (mutation, extra_mutation.is_empty()) {
        (mutation, true) => mutation,
        (mutation, false) => Some(extra_mutation.into_iter().fold(
            mutation.unwrap_or_else(|| Object::new(mutation_root)),
            |mutation, field| mutation.field(field),
        )),
    };

    // Create subscription type if enabled
    let subscription = subscription_fields.map(|_| {
        create_subscription_type(
            generated,
            subscription_root,
            max_rows,
            Arc::clone(&relationships),
            Arc::clone(&names),
            subscription_refresh,
            extra_subscription,
        )
    });

    // Build schema
    let mut builder = Schema::build(
        query_root,
        mutation.as_ref().map(|_| mutation_root),
        subscription.as_ref().map(|_| subscription_root),
    );
    if generated.enable_federation {
        builder = builder
            .enable_federation()
            .extension(NullableFederationEntity);
        let entity_state = Arc::new(EntityResolverState::new(
            generated,
            Arc::clone(&relationships),
            Arc::clone(&names),
            max_rows,
        ));
        builder = builder.entity_resolver(move |ctx| {
            let state = Arc::clone(&entity_state);
            FieldFuture::new(async move { resolve_entities(&ctx, state.as_ref()).await })
        });
    }

    // What the stream fields of the subscription root name.
    if subscription.is_some() {
        builder = builder.extension(AbsentRow);
        let (inputs, ordering) = stream_inputs(generated, names.as_ref());
        for input in inputs {
            builder = builder.register(input);
        }
        if let Some(ordering) = ordering {
            builder = builder.register(ordering);
        }
    }

    // Register all object types
    for (_, obj) in object_types {
        builder = builder.register(obj);
    }

    // Register query type
    builder = builder.register(query);
    for ty in extra_types {
        builder = builder.register(ty);
    }

    // Register mutation type if present
    if let Some(mutation) = mutation {
        builder = builder.register(mutation);
    }

    // Register subscription type if present
    if let Some(subscription) = subscription {
        builder = builder.register(subscription);
    }

    // Register scalar types
    // Every scalar the generated types actually name, rather than a fixed
    // list. A `geometry` column, a `raster` column and a database enum each
    // become a scalar under their own PostgreSQL name, because that is the
    // name a client's query declares its variables with -- and a scalar the
    // schema mentions but never registers makes the whole schema unbuildable.
    let (bool_exp_inputs, bool_exp_scalars) = crate::input::bool_exp::build_inputs(
        &generated.object_types,
        &generated.relationship_fields,
    );
    for input in bool_exp_inputs {
        builder = builder.register(input);
    }

    // Every scalar the generated types name. A sanitized spelling also keeps
    // the PostgreSQL type it came from, because that is what its description
    // should show; a scalar whose name did not change is described by its
    // GraphQL name. That keeps the description independent of which field --
    // or which array spelling, `_uuid` beside `uuid` -- the schema visits
    // first.
    let mut scalar_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut sanitized_sources: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for object in generated.object_types.values() {
        // Both halves. A column a role may set without seeing is named by the
        // insert input and by nothing a read produces, so collecting only the
        // readable fields leaves its scalar unregistered -- and a scalar the
        // schema mentions but never registers makes the whole schema
        // unbuildable, which costs the role every field it has.
        for field in object.fields.iter().chain(&object.writable_fields) {
            let name = leaf_scalar_name(&field.graphql_type);
            if let Some(source) = &field.sanitized_type {
                sanitized_sources.insert(name.clone(), source.clone());
            }
            scalar_names.insert(name);
        }
    }
    // Used as an argument type in its own right, whether or not any column is
    // one: `objects`, `_set` and the mutation inputs are still JSON.
    scalar_names.insert("JSON".to_string());
    // A function's arguments name scalars of their own: a table may have no
    // geometry column while a function takes one.
    let mut add_pg_type = |pg_type: &str| {
        let name = leaf_scalar_name(&crate::types::pg_type_to_graphql(pg_type));
        if let Some(source) = crate::types::sanitized_type_name(pg_type) {
            sanitized_sources.insert(name.clone(), source);
        }
        scalar_names.insert(name);
    };
    for function in &generated.function_fields {
        for (_, pg_type, _) in &function.arguments {
            add_pg_type(pg_type);
        }
    }
    // The same for the functions behind computed fields, whose arguments are
    // written where the field is asked for rather than at a root.
    for object in generated.object_types.values() {
        for field in &object.fields {
            for (_, pg_type, _) in &field.arguments {
                add_pg_type(pg_type);
            }
        }
    }
    for relationships in generated.relationship_fields.values() {
        for relationship in relationships {
            for (_, pg_type, _) in &relationship.arguments {
                add_pg_type(pg_type);
            }
        }
    }

    // Every scalar the boolean expressions name, which is more than the
    // scalars the columns are: a cast from a geometry names `geography`, and a
    // raster comparison names `geometry`. Taken from what was generated rather
    // than listed here, because a list here is a second place to keep in step
    // and it fell out of step twice.
    scalar_names.extend(bool_exp_scalars);

    for name in scalar_names {
        if matches!(name.as_str(), "Int" | "Float" | "String" | "Boolean" | "ID") {
            continue;
        }
        // An enum table's type is an enum, not a scalar. It reaches this list
        // because a column typed as one names it, and registering both would
        // define the same type twice.
        if generated.enum_types.contains_key(&name) {
            continue;
        }
        let source = sanitized_sources
            .get(&name)
            .map(String::as_str)
            .unwrap_or(name.as_str());
        builder = builder
            .register(Scalar::new(&name).description(format!("The PostgreSQL `{}` type.", source)));
    }

    // Register the boolean expression inputs -- one per table, plus one
    // comparison input per scalar the tables use.

    // A key as one object, for `update_x_by_pk(pk_columns: {...})`. Only the
    // by-key update spells its key this way; the by-key query and delete take
    // the columns as arguments, and both spellings are what a generated client
    // already sends.
    let mut key_inputs: HashMap<String, InputObject> = HashMap::new();
    for field in &generated.mutation_fields {
        if field.mutation_type != MutationType::UpdateByPk || field.pk_columns.is_empty() {
            continue;
        }
        let base_name = field.local_type_name.as_str();
        let type_name = format!("{}_pk_columns_input", base_name);
        let mut input = InputObject::new(&type_name)
            .description(format!("The primary key of one {} row.", base_name));
        for (column, pg_type) in &field.pk_columns {
            input = input.field(InputValue::new(
                names
                    .column(&field.schema_name, &field.table_name, column)
                    .unwrap_or(column),
                TypeRef::named_nn(exposed_pk_argument_type(
                    names.as_ref(),
                    &field.schema_name,
                    &field.table_name,
                    column,
                    pg_type,
                )),
            ));
        }
        key_inputs.insert(type_name, input);
    }
    for (_, input) in key_inputs {
        builder = builder.register(input);
    }

    // What a mutation writes. `objects` and `_set` were `JSON`, which accepts
    // anything and lets a client generate nothing: no completion, no codegen,
    // and a misspelled column reaching the database instead of being caught
    // before the request was sent. The same argument that made `where` a real
    // type applies unchanged.
    // Which types have an `_insert_input` at all, which is what a nested write
    // names. Collected first because a relationship may point at a table this
    // loop has not reached yet -- and because the answer is now a permission
    // question: a role granted `insert` on `article` and only `select` on
    // `author` gets an `article_insert_input`, and writing `author` inside it
    // would name a type nobody registered. async-graphql refuses to build a
    // schema with a dangling reference, so the whole role would have no schema
    // over one field it was never allowed to use.
    // Which types actually got each write input, recorded as they are built
    // rather than predicted from the object type's fields. The two answers
    // used to be the same and are not any more: an input is built from the
    // write permission's columns, so a table whose readable columns include a
    // number may still have no `_inc_input` -- and an argument naming a type
    // nobody registered is a schema async-graphql refuses to build, which
    // costs the role every field it has rather than the one it cannot use.
    let insertable_types: HashSet<&str> = generated
        .object_types
        .iter()
        .filter(|(_, object)| crate::input::mutation::is_insertable(&object.table))
        .map(|(type_name, _)| type_name.as_str())
        .collect();

    for (type_name, object) in &generated.object_types {
        let local_type_name = object.local_name.as_str();
        let table = &object.table;
        // Which columns a write may name, which is the write permission's
        // answer and not the read permission's. A role granted `columns:
        // ["age"]` on insert may not name `is_user` even where it can read it,
        // and the corpus tests exactly that: `field 'is_user' not found in
        // type: 'resident_insert_input'`.
        // Only real columns are written. A computed field is a function of the
        // row and a relationship is handled separately below.
        let writable_named = |allowed: Option<&crate::names::ColumnSet>| {
            object
                .writable_fields
                .iter()
                .filter(|field| {
                    let column = table_column_for(&names, table, &field.name);
                    table.get_column(column).is_some()
                        && allowed.is_none_or(|set| set.allows(column))
                })
                .collect::<Vec<&crate::schema::object::GraphQLField>>()
        };
        let writable = writable_named(None);
        let insert_fields = write_fields(object, &names, role, crate::role::Verb::Insert);
        let update_fields = write_fields(object, &names, role, crate::role::Verb::Update);
        if writable.is_empty() {
            continue;
        }

        let relationships = generated
            .relationship_fields
            .get(type_name)
            .map(|r| r.as_slice())
            .unwrap_or(&[]);
        let conflict_type = match table.unique_constraints.is_empty() {
            true => None,
            false => Some(format!("{}_on_conflict", local_type_name)),
        };

        if crate::input::mutation::is_insertable(table) {
            let mut insert = InputObject::new(format!("{}_insert_input", local_type_name))
                .description(format!("The columns of a new {} row.", local_type_name));
            let mut taken: HashSet<&str> = HashSet::new();
            for field in &insert_fields {
                // Every column optional: which ones the database insists on is
                // the database's answer, and a column that is NOT NULL with a
                // default does not have to be given.
                taken.insert(field.name.as_str());
                insert = insert.field(InputValue::new(
                    &field.name,
                    write_type_ref(&field.graphql_type),
                ));
            }
            // A nested write: the rows to insert beside this one. Only where
            // the far side is something this schema can write -- see
            // `insertable_types`.
            for relationship in relationships {
                if !insertable_types.contains(relationship.target_type.as_str()) {
                    continue;
                }
                // A relationship that is a function has no key to write the
                // new row under: what was inserted through one was inserted
                // attached to nothing.
                if matches!(
                    relationship.relationship,
                    postrust_core::schema_cache::Relationship::Computed { .. }
                ) {
                    continue;
                }
                if !taken.insert(relationship.name.as_str()) {
                    continue;
                }
                let suffix = match relationship.is_list {
                    true => "arr_rel_insert_input",
                    false => "obj_rel_insert_input",
                };
                insert = insert.field(InputValue::new(
                    &relationship.name,
                    TypeRef::named(format!("{}_{}", relationship.target_local_name, suffix)),
                ));
            }
            builder = builder.register(insert);

            // How this table is written as somebody else's nested row. Both
            // shapes carry an `on_conflict`, which is what makes a nested
            // upsert expressible.
            let data_type = format!("{}_insert_input", local_type_name);
            let mut object_rel =
                InputObject::new(format!("{}_obj_rel_insert_input", local_type_name))
                    .description(format!(
                        "One {} row written beside its parent.",
                        local_type_name
                    ))
                    .field(InputValue::new("data", TypeRef::named_nn(&data_type)));
            let mut array_rel =
                InputObject::new(format!("{}_arr_rel_insert_input", local_type_name))
                    .description(format!(
                        "{} rows written beside their parent.",
                        local_type_name
                    ))
                    .field(InputValue::new(
                        "data",
                        TypeRef::named_nn_list_nn(&data_type),
                    ));
            if let Some(conflict) = &conflict_type {
                object_rel =
                    object_rel.field(InputValue::new("on_conflict", TypeRef::named(conflict)));
                array_rel =
                    array_rel.field(InputValue::new("on_conflict", TypeRef::named(conflict)));
            }
            builder = builder.register(object_rel).register(array_rel);
        }

        if crate::input::mutation::is_updatable(table) {
            let mut set = InputObject::new(format!("{}_set_input", local_type_name))
                .description(format!("Columns of {} to replace.", local_type_name));
            let mut numeric = InputObject::new(format!("{}_inc_input", local_type_name))
                .description(format!("Columns of {} to add to.", local_type_name));
            let mut any_numeric = false;
            let mut any_jsonb = false;
            for field in &update_fields {
                set = set.field(InputValue::new(
                    &field.name,
                    write_type_ref(&field.graphql_type),
                ));
                // Every operator but `_set` works from the value that is there,
                // and so reads the column it writes.
                if !reads_what_it_writes(&names, table, field) {
                    continue;
                }
                if matches!(&field.graphql_type, crate::types::GraphQLType::Json) {
                    any_jsonb = true;
                }
                // Only a number can be added to, and a list of them is not a
                // number: `_inc` takes the scalar or nothing.
                if crate::schema::aggregate::is_incrementable(&field.graphql_type) {
                    any_numeric = true;
                    numeric = numeric.field(InputValue::new(
                        &field.name,
                        TypeRef::named(leaf_scalar_name(&field.graphql_type)),
                    ));
                }
            }
            builder = builder.register(set);
            // A table with nothing to add to gets no type for adding to it.
            if any_numeric {
                builder = builder.register(numeric);
            }

            // One entry of `update_x_many`: a filter and the values to write
            // where it matches. The whole list runs in one transaction, in the
            // order it was given, which is what makes it different from
            // sending the updates one at a time.
            let mut updates = InputObject::new(format!("{}_updates", local_type_name))
                .description(format!(
                    "One update to {}: which rows, and what to write.",
                    local_type_name
                ))
                .field(InputValue::new(
                    "where",
                    TypeRef::named_nn(crate::input::bool_exp::bool_exp_type_name(local_type_name)),
                ))
                .field(InputValue::new(
                    "_set",
                    TypeRef::named(format!("{}_set_input", local_type_name)),
                ));
            if any_numeric {
                updates = updates.field(InputValue::new(
                    "_inc",
                    TypeRef::named(format!("{}_inc_input", local_type_name)),
                ));
            }
            // What a document column may be told to do, one input per
            // operator: each takes a value of a different shape -- a
            // document, a key, an index, a path -- and only the columns that
            // hold documents may be told any of it. A table with none is not
            // given the operators at all, which is what says in the schema
            // that `_append` is not a thing to write there.
            for (operator, _) in JSONB_OPERATORS {
                if !any_jsonb {
                    break;
                }
                updates = updates.field(InputValue::new(
                    *operator,
                    TypeRef::named(jsonb_operator_input(local_type_name, operator)),
                ));
            }
            builder = builder.register(updates);
            if any_jsonb {
                for (operator, item) in JSONB_OPERATORS {
                    let mut input =
                        InputObject::new(jsonb_operator_input(local_type_name, operator))
                            .description(format!(
                                "Columns of {} to apply `{}` to.",
                                local_type_name, operator
                            ));
                    for field in &update_fields {
                        if !matches!(&field.graphql_type, crate::types::GraphQLType::Json)
                            || !reads_what_it_writes(&names, table, field)
                        {
                            continue;
                        }
                        input = input.field(InputValue::new(&field.name, item()));
                    }
                    builder = builder.register(input);
                }
            }
        }
    }

    // A function's own arguments, under a name of their own so they cannot
    // collide with `where` or `limit`.
    for function in &generated.function_fields {
        if function.arguments.is_empty() {
            continue;
        }
        let mut args = InputObject::new(format!("{}_args", function.name))
            .description(format!("Arguments to {}.", function.name));
        for (name, pg_type, _) in &function.arguments {
            let scalar = crate::types::pg_type_to_graphql(pg_type).to_string();
            // Nullable, whether or not the parameter has a default. Every
            // PostgreSQL argument accepts a null, and a client passing one
            // through a variable declares it as the nullable type -- `query
            // ($point: json)` used where `json!` was expected is a query the
            // spec's variable rule refuses. Whether a defaulted argument may
            // be left out entirely is enforced where the call is written,
            // which is the only place that can tell.
            args = args.field(InputValue::new(name, TypeRef::named(scalar)));
        }
        builder = builder.register(args);
    }

    // The same for a computed relationship's function, which takes its
    // arguments where it is embedded rather than at the root. Named after the
    // type and the field, since two tables may reach the same function and one
    // table may reach two.
    for (type_name, relationships) in &generated.relationship_fields {
        let local_type_name = generated
            .object_types
            .get(type_name)
            .map(|object| object.local_name.as_str())
            .unwrap_or(type_name);
        for relationship in relationships {
            if relationship.arguments.is_empty() {
                continue;
            }
            let mut args =
                InputObject::new(computed_args_type_name(local_type_name, &relationship.name))
                    .description(format!(
                        "Arguments to {}, beside the row it is asked of.",
                        relationship.name
                    ));
            for (name, pg_type, _) in &relationship.arguments {
                let scalar = crate::types::pg_type_to_graphql(pg_type).to_string();
                // Nullable, for the reason the function arguments above are.
                args = args.field(InputValue::new(name, TypeRef::named(scalar)));
            }
            builder = builder.register(args);
        }
    }

    // And for a computed *column*'s function, which likewise takes its
    // arguments where the field is asked for. `locations { distance(args: {
    // from: ... }) }` -- the field is a function of the row and of what the
    // caller wants measured against it.
    for object in generated.object_types.values() {
        let local_type_name = object.local_name.as_str();
        for field in &object.fields {
            if field.arguments.is_empty() {
                continue;
            }
            let mut args = InputObject::new(computed_args_type_name(local_type_name, &field.name))
                .description(format!(
                    "Arguments to {}, beside the row it is asked of.",
                    field.name
                ));
            for (name, pg_type, _) in &field.arguments {
                let scalar = crate::types::pg_type_to_graphql(pg_type).to_string();
                // Nullable, for the reason the function arguments above are.
                args = args.field(InputValue::new(name, TypeRef::named(scalar)));
            }
            builder = builder.register(args);
        }
    }

    // What a predicate over a related set may ask. Registered only for the
    // tables something points at with a to-many relationship, which is the
    // only place the field naming them exists -- and which the role may
    // aggregate, since without that the field is not there either.
    {
        use crate::input::bool_exp as be;
        let mut targets: BTreeMap<&str, &str> = BTreeMap::new();
        for relationships in generated.relationship_fields.values() {
            for relationship in relationships {
                if relationship.is_list && relationship.aggregates {
                    targets.insert(
                        relationship.target_local_name.as_str(),
                        relationship.target_type.as_str(),
                    );
                }
            }
        }
        for (target, target_type) in targets {
            let Some(object) = generated.object_types.get(target_type) else {
                continue;
            };
            // A boolean column is what `bool_and` and `bool_or` fold, and a
            // GraphQL enum may not be empty -- so a table with none gets
            // neither the aggregates nor the enum naming their columns.
            let booleans: Vec<&str> = object
                .fields
                .iter()
                .filter(|field| {
                    object.table.get_column(&field.name).is_some()
                        && matches!(field.graphql_type, crate::types::GraphQLType::Boolean)
                })
                .map(|field| field.name.as_str())
                .collect();

            let mut over = InputObject::new(be::aggregate_bool_exp_type_name(target)).description(
                format!("A question about the whole set of related {} rows.", target),
            );
            for function in be::AGGREGATE_PREDICATES {
                if function != "count" && booleans.is_empty() {
                    continue;
                }
                over = over.field(InputValue::new(
                    function,
                    TypeRef::named(be::aggregate_bool_exp_function(target, function)),
                ));

                // `count` may be told which columns to count, as the field
                // itself may; `bool_and` folds exactly one.
                let (arguments, predicate) = match function {
                    "count" => (
                        TypeRef::named_nn_list(crate::input::order_by::select_column_type_name(
                            target,
                        )),
                        be::comparison_type_name("Int"),
                    ),
                    _ => (
                        TypeRef::named_nn(be::aggregate_bool_exp_columns(target, function)),
                        be::comparison_type_name("Boolean"),
                    ),
                };
                let mut input = InputObject::new(be::aggregate_bool_exp_function(target, function))
                    .description(format!(
                        "`{}` over the related {} rows, and what it has to be.",
                        function, target
                    ))
                    .field(InputValue::new("arguments", arguments))
                    .field(InputValue::new("distinct", TypeRef::named("Boolean")))
                    .field(InputValue::new(
                        "filter",
                        TypeRef::named(be::bool_exp_type_name(target)),
                    ))
                    .field(InputValue::new("predicate", TypeRef::named_nn(predicate)));
                if function == "count" {
                    input = input.description(format!(
                        "How many related {} rows there have to be.",
                        target
                    ));
                }
                builder = builder.register(input);

                if function != "count" {
                    let mut columns = Enum::new(be::aggregate_bool_exp_columns(target, function))
                        .description(format!("A boolean column of {}.", target));
                    for name in &booleans {
                        columns = columns.item(EnumItem::new(*name));
                    }
                    builder = builder.register(columns);
                }
            }
            builder = builder.register(over);
        }
    }

    // Upserts. A table with no unique constraint has no conflict to resolve,
    // and a GraphQL enum may not be empty, so it gets none of these types
    // rather than an unusable set of them.
    for object in generated.object_types.values() {
        let local_type_name = object.local_name.as_str();
        // What an upsert may write, which is the update permission's answer
        // and not the read permission's: `update_columns` names columns to
        // overwrite, so a role that may set a column without seeing it may
        // name it here. Where no update permission narrows them these are the
        // table's own columns, which is what the enum listed before.
        let mut updatable_columns = write_fields(object, &names, role, crate::role::Verb::Update);
        // What it writes is `EXCLUDED`'s, the row that was not inserted, and
        // PostgreSQL counts reading a column of that as reading the table's.
        updatable_columns.retain(|field| reads_what_it_writes(&names, &object.table, field));
        if object.table.unique_constraints.is_empty() {
            continue;
        }

        let mut constraints =
            Enum::new(format!("{}_constraint", local_type_name)).description(format!(
                "A uniqueness of {} that an insert may conflict with.",
                local_type_name
            ));
        for (name, columns) in &object.table.unique_constraints {
            constraints = constraints
                .item(EnumItem::new(name).description(format!("unique ({})", columns.join(", "))));
        }

        let mut updatable = Enum::new(format!("{}_update_column", local_type_name)).description(
            format!("A column of {} an upsert may write.", local_type_name),
        );
        for field in &updatable_columns {
            updatable = updatable.item(EnumItem::new(&field.name));
        }
        // No update permission, or one granting no column, leaves the enum with no
        // members, which is not a legal type -- and dropping the enum would
        // drop `on_conflict` with it, so an insert that names one would fail
        // to build rather than be refused. Hasura's answer is a member that
        // names no column: the upsert is still expressible, `update_columns:
        // []` still means `DO NOTHING`, and naming the placeholder is refused
        // where it is used. `article_on_conflict_restricted_role.yaml` tests
        // both halves.
        if updatable_columns.is_empty() {
            updatable = updatable.item(
                EnumItem::new(PLACEHOLDER_COLUMN)
                    .description("No column may be written by this upsert."),
            );
        }

        let on_conflict = InputObject::new(format!("{}_on_conflict", local_type_name))
            .description(format!(
                "What to do when an insert into {} conflicts.",
                local_type_name
            ))
            .field(InputValue::new(
                "constraint",
                TypeRef::named_nn(format!("{}_constraint", local_type_name)),
            ))
            // An empty list is `DO NOTHING`, which is how Hasura spells "leave
            // the row that is already there alone" -- and is the default, so
            // `on_conflict: {constraint: article_pkey}` means exactly that
            // rather than being refused for saying nothing about columns.
            .field(
                InputValue::new(
                    "update_columns",
                    TypeRef::named_nn_list_nn(format!("{}_update_column", local_type_name)),
                )
                .default_value(Value::List(Vec::new())),
            )
            .field(InputValue::new(
                "where",
                TypeRef::named(crate::input::bool_exp::bool_exp_type_name(local_type_name)),
            ));

        builder = builder
            .register(constraints)
            .register(updatable)
            .register(on_conflict);
    }

    // The enums generated from enum tables.
    for (type_name, members) in &generated.enum_types {
        let mut generated_enum =
            Enum::new(type_name).description(format!("The values {} allows.", type_name));
        for (value, comment) in members {
            let item = EnumItem::new(value);
            generated_enum = generated_enum.item(match comment {
                Some(description) => item.description(description),
                None => item,
            });
        }
        builder = builder.register(generated_enum);
    }

    // Ordering: one input per table, one column enum per table, and the single
    // direction enum they all share.
    let (order_inputs, order_enums) = crate::input::order_by::build_inputs(
        &generated.object_types,
        &generated.relationship_fields,
    );
    for input in order_inputs {
        builder = builder.register(input);
    }
    for enum_type in order_enums {
        builder = builder.register(enum_type);
    }

    builder
        .finish()
        .map_err(|e| GraphQLError::SchemaError(e.to_string()))
}

/// Create an object type from a TableObjectType.
/// The enum member that stands in for an update permission granting no column.
///
/// Hasura's spelling, and it is load-bearing: `article_update_column` must be
/// a legal enum for `article_on_conflict` to exist, and `on_conflict` must
/// exist for an insert that carries one to be refused rather than unbuildable.
const PLACEHOLDER_COLUMN: &str = "_PLACEHOLDER";

/// The name of a table's mutation response type.
pub fn mutation_response_type_name(base_name: &str) -> String {
    format!("{}_mutation_response", base_name)
}

/// Build the `<table>_mutation_response` object.
///
/// Every bulk mutation answers with this rather than with the rows directly.
/// `affected_rows` is the count PostgreSQL reports, which is not the length of
/// `returning`: a client may ask for no rows back at all and still need to know
/// how many were touched, and that is the usual case for a delete.
fn create_mutation_response_type(base_name: &str, row_type: &str, returning: bool) -> Object {
    let response_name = mutation_response_type_name(base_name);

    let response = Object::new(&response_name)
        .description(format!("The rows {} changed, and how many.", base_name))
        .field(Field::new(
            "affected_rows",
            TypeRef::named_nn(TypeRef::INT),
            |ctx| {
                FieldFuture::new(async move {
                    if let Some(Value::Object(map)) = ctx.parent_value.as_value() {
                        if let Some(value) = map.get(&async_graphql::Name::new("affected_rows")) {
                            return Ok(Some(FieldValue::value(value.clone())));
                        }
                    }
                    Ok(Some(FieldValue::value(Value::from(0))))
                })
            },
        ));
    // A table this role may write and not read has no row type, so there is
    // nothing for `returning` to be a list of. Hasura answers such a write
    // with the count alone, and the corpus asks for nothing else.
    if !returning {
        return response;
    }
    response.field(Field::new(
        "returning",
        TypeRef::named_nn_list_nn(row_type.to_string()),
        |ctx| {
            FieldFuture::new(async move {
                let rows = match ctx.parent_value.as_value() {
                    Some(Value::Object(map)) => {
                        match map.get(&async_graphql::Name::new("returning")) {
                            Some(Value::List(items)) => items.clone(),
                            _ => Vec::new(),
                        }
                    }
                    _ => Vec::new(),
                };
                Ok(Some(FieldValue::list(
                    rows.into_iter().map(FieldValue::value),
                )))
            })
        },
    ))
}

/// Build every aggregate type for one table.
///
/// Four kinds, and they nest: `<t>_aggregate` holds `aggregate` and `nodes`,
/// `<t>_aggregate_fields` holds `count` and one field per function, and each
/// function has a type of its own holding the columns it applies to.
fn create_aggregate_types(base_name: &str, object: &TableObjectType) -> Vec<Object> {
    use crate::schema::aggregate as agg;

    let mut types = Vec::new();

    // `<t>_aggregate`: the rows, and the numbers about them.
    let fields_type = agg::aggregate_fields_type_name(base_name);
    // Whether there are rows to hand back beside the numbers. A role granted
    // "how many" and not "which" has no row type, so `nodes` has nothing to be
    // a list of.
    let has_rows = !object.fields.is_empty();
    let mut over = Object::new(agg::aggregate_type_name(base_name))
        .description(match has_rows {
            true => format!("Aggregates over {}, with the rows themselves.", base_name),
            false => format!("Aggregates over {}.", base_name),
        })
        .field(Field::new(
            "aggregate",
            TypeRef::named(&fields_type),
            |ctx| FieldFuture::new(async move { Ok(child_of(&ctx, "aggregate")) }),
        ));
    if has_rows {
        over = over.field(Field::new(
            "nodes",
            TypeRef::named_nn_list_nn(object.name.clone()),
            |ctx| {
                FieldFuture::new(async move {
                    let rows = match child_value(&ctx, "nodes") {
                        Some(Value::List(items)) => items,
                        _ => Vec::new(),
                    };
                    Ok(Some(FieldValue::list(
                        rows.into_iter().map(FieldValue::value),
                    )))
                })
            },
        ));
    }
    types.push(over);

    // `<t>_aggregate_fields`: count, and one field per function.
    let mut count = Field::new("count", TypeRef::named_nn(TypeRef::INT), |ctx| {
        // Read under the name it was asked for, not under `count`.
        // Two counts of different things sit in one selection --
        // `count` beside `distinct_authors: count(columns: [author_id],
        // distinct: true)` -- and they are different numbers.
        let key = ctx.ctx.field().alias().unwrap_or("count").to_string();
        FieldFuture::new(async move {
            Ok(Some(FieldValue::value(
                child_value(&ctx, &key).unwrap_or(Value::from(0)),
            )))
        })
    });
    // `count(columns:)` counts the rows where those columns are not null, and
    // `distinct` counts distinct values among them. Neither is offered where
    // the role may name no column: `count` is then a count of rows and nothing
    // else, and the corpus tests exactly that -- `'count' has no argument
    // named 'columns'`.
    if has_rows {
        count = count
            .argument(InputValue::new(
                "columns",
                TypeRef::named_nn_list(agg_select_column(base_name)),
            ))
            .argument(InputValue::new("distinct", TypeRef::named("Boolean")));
    }
    let mut aggregate_fields = Object::new(&fields_type)
        .description(format!("Aggregate functions over {}.", base_name))
        .field(count);

    for (function, returns, columns) in agg::functions_for(object) {
        let function_type = agg::function_fields_type_name(base_name, function);
        let mut per_column = Object::new(&function_type).description(format!(
            "`{}` of each {} column it applies to.",
            function, base_name
        ));
        for column in &columns {
            let column_name = column.clone();
            let type_name = agg::field_type_for(object, column, returns);
            per_column =
                per_column.field(Field::new(column, TypeRef::named(type_name), move |ctx| {
                    let column_name = column_name.clone();
                    FieldFuture::new(async move {
                        Ok(child_value(&ctx, &column_name).map(FieldValue::value))
                    })
                }));
        }
        types.push(per_column);

        let owned = function.to_string();
        aggregate_fields = aggregate_fields.field(Field::new(
            function,
            TypeRef::named(&function_type),
            move |ctx| {
                let owned = owned.clone();
                FieldFuture::new(async move { Ok(child_of(&ctx, &owned)) })
            },
        ));
    }

    types.push(aggregate_fields);
    types
}

/// The column enum a `count(columns:)` draws from.
fn agg_select_column(base_name: &str) -> String {
    crate::input::order_by::select_column_type_name(base_name)
}

/// The cache without the tables that have no columns.
///
/// `CREATE TABLE t ()` is a table, and a GraphQL object or input has to have
/// a field: its types could not be built, and that took every other table's
/// API down with it. Taken out here, of the cache as the database has it,
/// and not where types are made: a role's view of a table it may count and
/// not read has no columns either, and that one is served.
fn with_something_in_every_table(cache: Arc<SchemaCache>) -> Arc<SchemaCache> {
    if cache.tables.values().all(|table| !table.columns.is_empty()) {
        return cache;
    }
    let mut kept = (*cache).clone();
    kept.tables.retain(|_, table| {
        let has_columns = !table.columns.is_empty();
        if !has_columns {
            tracing::warn!(
                "GraphQL: {}.{} has no columns, which no GraphQL type can say; it is left out",
                table.schema,
                table.name
            );
        }
        has_columns
    });
    Arc::new(kept)
}

/// The key a relationship's rows are kept under in their parent's row.
///
/// A relationship can be asked for more than once in one selection, each
/// time under another alias and with its own arguments and fields:
/// `printed: books(where: ..)` beside `gone: books(where: ..)`. Each is a
/// reading of its own, so each has a key of its own. The alias alone would
/// not do, since `name: author { .. }` may sit beside a column called `name`,
/// which is kept under the column's name whatever it is aliased to; a colon
/// is in no GraphQL name.
fn embed_key(name: &str, alias: Option<&str>) -> String {
    match alias {
        Some(alias) if alias != name => format!("{name}:{alias}"),
        _ => name.to_string(),
    }
}

/// The field an [`embed_key`] is a reading of.
fn embed_field(key: &str) -> &str {
    key.split_once(':').map_or(key, |(name, _)| name)
}

/// The key of the field being resolved.
fn own_embed_key(ctx: &ResolverContext<'_>) -> String {
    let field = ctx.ctx.field();
    embed_key(field.name(), field.alias())
}

/// One key of the parent object, as a value.
fn child_value(ctx: &ResolverContext<'_>, key: &str) -> Option<Value> {
    match ctx.parent_value.as_value() {
        Some(Value::Object(map)) => map.get(&async_graphql::Name::new(key)).cloned(),
        _ => None,
    }
}

/// One key of the parent object, as a resolvable child.
///
/// `None` where the key is absent or null, which is what a client that did not
/// ask for that aggregate should see.
fn child_of<'a>(ctx: &ResolverContext<'_>, key: &str) -> Option<FieldValue<'a>> {
    match child_value(ctx, key) {
        None | Some(Value::Null) => None,
        Some(value) => Some(FieldValue::value(value)),
    }
}

/// A permission that could not be applied, said as the grant it was asked of.
fn refused(fault: &crate::role::Fault, verb: crate::role::Verb) -> async_graphql::Error {
    coded_error(fault.code(), fault.for_verb(verb))
}

/// An error carrying the code Hasura would give it.
///
/// The default coding reads the message, and a refusal written here has no
/// word in it that a message from PostgreSQL would not also have -- so it says
/// so itself rather than being guessed at.
fn coded_error(code: &'static str, message: impl Into<String>) -> async_graphql::Error {
    let mut error = async_graphql::Error::new(message);
    let mut extensions = async_graphql::ErrorExtensionValues::default();
    extensions.set("code", code);
    error.extensions = Some(extensions);
    error
}

/// A refusal the client could have avoided by writing the request differently.
fn validation_error(message: impl Into<String>) -> async_graphql::Error {
    coded_error("validation-failed", message)
}

/// A database error, classified the way Hasura classifies it.
///
/// PostgreSQL's own message is the whole of what either server says about
/// what went wrong; what Hasura adds is a word for *which kind* of wrong,
/// taken from the SQLSTATE rather than from the text: `Uniqueness violation.
/// duplicate key value violates unique constraint "author_name_key"`. A client
/// reporting that to a user is reporting text it already ships.
///
/// Read from the code, never from the message. The message is localised, the
/// code is not, and every attempt to tell these apart by reading English is
/// wrong the first time a server runs in another language.
fn database_error(error: sqlx::Error) -> async_graphql::Error {
    let sqlx::Error::Database(db) = &error else {
        return async_graphql::Error::new(error.to_string());
    };
    let described = match db.code().as_deref() {
        // Class 23, integrity constraint violation: the four PostgreSQL
        // raises and Hasura names.
        Some("23505") => "Uniqueness violation. ",
        Some("23502") => "Not-NULL violation. ",
        Some("23503") => "Foreign key violation. ",
        Some("23514") => "Check constraint violation. ",
        // Everything else is answered with PostgreSQL's own words and no
        // heading. Inventing one for a class Hasura says nothing about would
        // be a difference rather than a match.
        _ => "",
    };
    // Marked as the database's own, for `code_for`: an error with no code
    // and no place in the answer is otherwise taken for a document refused
    // before anything ran, and `operator does not exist` is not that.
    let error = async_graphql::Error {
        message: format!("{}{}", described, db.message()),
        source: Some(Arc::new(crate::hasura::FromDatabase)),
        extensions: None,
    };
    // And the code, where the SQLSTATE says which one. Only the codes Hasura's
    // corpus pins are set: everything else is left for `code_for` to classify,
    // which is a guess from the message text and says so. Replacing that guess
    // wholesale would be the same guess with fewer places to notice it.
    let coded = match db.code().as_deref() {
        Some(code) if code.starts_with("23") => Some("constraint-violation"),
        // A `LIKE` pattern that ends mid-escape. Not a data exception to
        // Hasura -- the pattern came from the request, so the request is what
        // was wrong.
        Some("22025") => Some("bad-request"),
        // A negative `OFFSET`, and the rest of class 22 with it.
        Some(code) if code.starts_with("22") => Some("data-exception"),
        _ => None,
    };
    match coded {
        Some(code) => at_code(error, code),
        None => error,
    }
}

/// The same error, coded as Hasura codes it.
fn at_code(mut error: async_graphql::Error, code: &'static str) -> async_graphql::Error {
    let mut extensions = error.extensions.take().unwrap_or_default();
    extensions.set("code", code);
    error.extensions = Some(extensions);
    error
}

/// The same error, told where in the request it happened.
///
/// Hasura names the place a write went wrong inside the *arguments* --
/// `$.selectionSet.insert_author.args.objects[0].bio` -- and a response path
/// cannot say that: it names fields of the answer, and the answer has no
/// `objects`. So the path is written where the error is raised, by whoever
/// knows which row and which column it is about, and
/// [`crate::hasura::path_for`] prefers it over the response path.
fn at_path(mut error: async_graphql::Error, path: &str) -> async_graphql::Error {
    let mut extensions = error.extensions.take().unwrap_or_default();
    extensions.set("path", path);
    error.extensions = Some(extensions);
    error
}

fn create_object_type(
    obj: &TableObjectType,
    relationships: &[RelationshipField],
    federation_entity: Option<&FederationEntity>,
    // Fields extensions add, as (extension, name, field). One that takes the
    // name of anything else on the type is an error: unlike a relationship,
    // nothing derived it, so there is no sensible loser to leave out.
    added: Vec<(String, String, Field)>,
    // Whether the row at the end of a relationship may be one this schema's
    // role is not shown.
    may_be_withheld: &dyn Fn(&RelationshipField) -> bool,
) -> Result<Object, String> {
    let mut object = Object::new(&obj.name);
    let entity_is_shared = federation_entity.is_some_and(|entity| entity.shared);
    if let Some(entity) = federation_entity {
        object = object.key(entity.key_fields_sdl());
    }
    if entity_is_shared {
        object = object.shareable();
    }

    // A table with no comment still gets a description, because Hasura gives
    // one and a client generating documentation from the schema would
    // otherwise show a blank where it used to show this.
    object = match obj.description() {
        // An empty description is one that was given and is empty: metadata
        // said the type has none, which is not the same as saying nothing.
        Some("") => object,
        Some(desc) => object.description(desc),
        None => object.description(format!(
            "columns and relationships of \"{}\"",
            obj.table_name()
        )),
    };

    // A GraphQL object may not have two fields of one name, and a schema that
    // tries to build one aborts the process rather than returning an error.
    // Relationship names are derived from the table they point at, so a
    // foreign key column named after its own target -- `pizza.crust`
    // referencing `crust`, which is an ordinary way to write that schema --
    // produces exactly that clash.
    //
    // The column wins. It is the table's own data, it is what a client's
    // existing queries select, and dropping it to keep a derived name would
    // lose something the schema actually says. The relationship is left out
    // and said so, which is what Hasura does with the same clash: the
    // metadata is marked inconsistent and the field is simply not there.
    let mut taken: HashSet<String> = obj.fields.iter().map(|f| f.name.clone()).collect();

    // Collected rather than added as they are built, so they can go on in name
    // order -- which is the order Hasura answers introspection in, and does not
    // depend on which column the catalogue happened to list first.
    let mut fields: Vec<(String, Field)> = Vec::new();

    for field in &obj.fields {
        let field_name = field.name.clone();
        let field_type = graphql_type_ref(&field.type_string());
        // A document-valued column can be asked for one part of itself, the
        // same way `#>` reads one. It is answered here rather than in SQL
        // because the same column may be asked for under several aliases --
        // `c32_json(path: "a")` beside `c32_json(path: "arr[0]")` -- and
        // one projection cannot carry both.
        let takes_path = matches!(&field.graphql_type, crate::types::GraphQLType::Json)
            || matches!(
                &field.graphql_type,
                crate::types::GraphQLType::Custom(name) if name == "json"
            );

        // Create field with resolver that extracts from parent async_graphql::Value
        // The query resolver stores rows as FieldValue::value(Value::Object)
        // so we use as_value() to get the Value and extract fields from the Object
        let gql_field = Field::new(&field.name, field_type, move |ctx| {
            let field_name = field_name.clone();
            FieldFuture::new(async move {
                // Get the parent value as async_graphql::Value using as_value()
                if let Some(Value::Object(map)) = ctx.parent_value.as_value() {
                    // Convert field name to async_graphql::Name for lookup
                    let key = async_graphql::Name::new(&field_name);
                    let path = match takes_path {
                        true => ctx.args.get("path").and_then(|v| v.string().ok()),
                        false => None,
                    };
                    match map.get(&key) {
                        // A null is the answer, not a value to resolve. An
                        // enum-typed column said so with `internal: invalid
                        // item for enum` rather than answering null, because a
                        // null is not one of its members.
                        Some(Value::Null) => return Ok(None),
                        Some(val) => {
                            let val = match path {
                                Some(path) => walk_json_path(val, path)?,
                                None => val.clone(),
                            };
                            return match val {
                                Value::Null => Ok(None),
                                val => Ok(Some(FieldValue::value(val))),
                            };
                        }
                        None => {}
                    }
                }

                // Field not found or parent not a Value::Object
                Ok(None)
            })
        });

        let gql_field = match takes_path {
            true => gql_field.argument(
                InputValue::new("path", TypeRef::named("String")).description("JSON select path"),
            ),
            false => gql_field,
        };

        // A computed field whose function takes more than the row: the
        // caller writes those under `args`, for the reason a computed
        // relationship's are written there.
        let gql_field = match field.arguments.is_empty() {
            true => gql_field,
            false => gql_field.argument(InputValue::new(
                "args",
                TypeRef::named_nn(computed_args_type_name(&obj.local_name, &field.name)),
            )),
        };

        let gql_field = if let Some(desc) = &field.description {
            gql_field.description(desc)
        } else {
            gql_field
        };
        fields.push((field.name.clone(), gql_field));
    }

    // Relationship fields. The query resolver embeds related rows into the
    // parent JSON before returning it, so these read from the parent value the
    // same way column fields do.
    for rel in relationships {
        if !taken.insert(rel.name.clone()) {
            tracing::warn!(
                "{}: not exposing the relationship to \"{}\" as `{}` -- the table \
                 already has a column of that name",
                obj.name,
                rel.target_type,
                rel.name
            );
            continue;
        }
        let field_type = if rel.is_list {
            TypeRef::named_nn_list_nn(&rel.target_type)
        } else if always_present(rel, &obj.table) && !may_be_withheld(rel) {
            TypeRef::named_nn(&rel.target_type)
        } else {
            TypeRef::named(&rel.target_type)
        };

        let is_list = rel.is_list;
        let mut gql_field = Field::new(&rel.name, field_type, move |ctx| {
            FieldFuture::new(async move {
                if let Some(Value::Object(map)) = ctx.parent_value.as_value() {
                    let key = async_graphql::Name::new(own_embed_key(&ctx));
                    match map.get(&key) {
                        // A row that points at nothing has no related row, and
                        // the answer to that is null -- not an object whose
                        // every field is null, which is what handing a null
                        // parent value to the field resolvers produced.
                        Some(Value::Null) if !is_list => return Ok(None),
                        Some(val) => return Ok(Some(FieldValue::value(val.clone()))),
                        None => {}
                    }
                }
                Ok(None)
            })
        });

        // The same arguments the root field takes. An embedded list is a list
        // like any other: a client showing the five most recent articles of an
        // author has nowhere else to say so, and without these the only way to
        // narrow one is to fetch all of it and discard the rest in the client.
        // A to-one relationship is left alone -- there is nothing to order or
        // page through when the answer is one row.
        // A computed relationship's function may take more than the row --
        // "the articles of this author matching a search" -- and `args` is
        // where the caller writes them, so a term called `limit` cannot shadow
        // the one that pages the result.
        if !rel.arguments.is_empty() {
            gql_field = gql_field.argument(InputValue::new(
                "args",
                TypeRef::named_nn(computed_args_type_name(&obj.local_name, &rel.name)),
            ));
        }
        if rel.is_list {
            gql_field = gql_field
                .argument(InputValue::new(
                    "distinct_on",
                    TypeRef::named_nn_list(crate::input::order_by::select_column_type_name(
                        &rel.target_local_name,
                    )),
                ))
                .argument(InputValue::new(
                    "where",
                    TypeRef::named(crate::input::bool_exp::bool_exp_type_name(
                        &rel.target_local_name,
                    )),
                ))
                .argument(InputValue::new(
                    "order_by",
                    TypeRef::named_nn_list(crate::input::order_by::order_by_type_name(
                        &rel.target_local_name,
                    )),
                ))
                .argument(InputValue::new("limit", TypeRef::named("Int")))
                .argument(InputValue::new("offset", TypeRef::named("Int")));
        }

        let gql_field = if let Some(desc) = &rel.description {
            gql_field.description(desc)
        } else {
            gql_field
        };
        fields.push((rel.name.clone(), gql_field));

        // `author { articles_aggregate { aggregate { count } } }` -- the count
        // of a row's children without fetching them, which is the query behind
        // every "12 comments" beside a post. Only for a relationship to many:
        // counting one row is not a question anyone asks. And only where the
        // role may aggregate those rows, by the permission on their table.
        if rel.is_list && rel.aggregates {
            let aggregate_field = format!("{}_aggregate", rel.name);
            if taken.insert(aggregate_field.clone()) {
                fields.push((
                    aggregate_field.clone(),
                    Field::new(
                        &aggregate_field,
                        TypeRef::named_nn(crate::schema::aggregate::aggregate_type_name(
                            &rel.target_local_name,
                        )),
                        move |ctx| {
                            FieldFuture::new(async move {
                                // Absent where the parent has no children at
                                // all; the aggregate type's own resolvers read
                                // a missing key as zero and an empty list.
                                Ok(Some(FieldValue::value(
                                    child_value(&ctx, &own_embed_key(&ctx)).unwrap_or(Value::Null),
                                )))
                            })
                        },
                    )
                    // The same arguments the list itself takes. "How many of
                    // this author's articles were published this year" is the
                    // question a count is usually asked as, and without a
                    // `where` there is no way to write it.
                    .argument(InputValue::new(
                        "distinct_on",
                        TypeRef::named_nn_list(crate::input::order_by::select_column_type_name(
                            &rel.target_local_name,
                        )),
                    ))
                    .argument(InputValue::new(
                        "where",
                        TypeRef::named(crate::input::bool_exp::bool_exp_type_name(
                            &rel.target_local_name,
                        )),
                    ))
                    .argument(InputValue::new(
                        "order_by",
                        TypeRef::named_nn_list(crate::input::order_by::order_by_type_name(
                            &rel.target_local_name,
                        )),
                    ))
                    .argument(InputValue::new("limit", TypeRef::named("Int")))
                    .argument(InputValue::new("offset", TypeRef::named("Int")))
                    .description(format!("Aggregates over {}.", rel.name)),
                ));
                // Counting the rows a function answers with means calling it,
                // so the aggregate takes whatever the function takes.
                if !rel.arguments.is_empty() {
                    let last = fields.len() - 1;
                    let (name, field) = fields.remove(last);
                    fields.push((
                        name,
                        field.argument(InputValue::new(
                            "args",
                            TypeRef::named_nn(computed_args_type_name(&obj.local_name, &rel.name)),
                        )),
                    ));
                }
            }
        }
    }

    for (owner, name, field) in added {
        if !taken.insert(name.clone()) {
            return Err(format!(
                "extension \"{owner}\" adds the field \"{name}\" to \"{}\", which already has \
                 one of that name",
                obj.name
            ));
        }
        fields.push((name, field));
    }

    fields.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (_, field) in fields {
        object = object.field(field);
    }

    Ok(object)
}

/// A root field, whichever root it is on.
///
/// A query field and a subscription field take the same arguments and mean the
/// same by them -- the difference is only whether the answer is sent once or
/// whenever it changes -- and the two builders share no trait of their own, so
/// this is what lets the argument list be written once.
trait RootField: Sized {
    fn with_argument(self, value: InputValue) -> Self;
}

impl RootField for Field {
    fn with_argument(self, value: InputValue) -> Self {
        self.argument(value)
    }
}

impl RootField for SubscriptionField {
    fn with_argument(self, value: InputValue) -> Self {
        self.argument(value)
    }
}

/// The five arguments that narrow a set of rows, in the order Hasura lists
/// them.
fn with_row_arguments<F: RootField>(field: F, type_name: &str) -> F {
    with_row_arguments_named(field, type_name, true)
}

/// The same, where `columns` says whether the table has any to name.
///
/// A table a role may count and not read has none: there is no column enum to
/// order by and none to be distinct on, so those two arguments are not there
/// -- and could not be, since the types they name are not built either. What
/// is left still narrows the set being counted, which is the whole of what
/// such a root is for.
fn with_row_arguments_named<F: RootField>(field: F, type_name: &str, columns: bool) -> F {
    let mut field = field;
    if columns {
        field = field.with_argument(InputValue::new(
            "distinct_on",
            TypeRef::named_nn_list(crate::input::order_by::select_column_type_name(type_name)),
        ));
    }
    field = field
        .with_argument(InputValue::new("limit", TypeRef::named("Int")))
        .with_argument(InputValue::new("offset", TypeRef::named("Int")));
    if columns {
        field = field.with_argument(InputValue::new(
            "order_by",
            TypeRef::named_nn_list(crate::input::order_by::order_by_type_name(type_name)),
        ));
    }
    field.with_argument(InputValue::new(
        "where",
        TypeRef::named(crate::input::bool_exp::bool_exp_type_name(type_name)),
    ))
}

/// One argument per primary key column, named and typed after the column
/// itself rather than assuming an integer `id`.
fn with_key_arguments<F: RootField>(
    field: F,
    schema_name: &str,
    table_name: &str,
    pk_columns: &[(String, String)],
    names: &crate::names::NameOverrides,
) -> F {
    let mut field = field;
    for (column, pg_type) in pk_columns {
        field = field.with_argument(InputValue::new(
            names
                .column(schema_name, table_name, column)
                .unwrap_or(column),
            TypeRef::named_nn(exposed_pk_argument_type(
                names,
                schema_name,
                table_name,
                column,
                pg_type,
            )),
        ));
    }
    field
}

/// Create the Query type with all table query fields.
fn create_query_type(
    generated: &GeneratedSchema,
    root_name: &str,
    max_rows: Option<i64>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
) -> Object {
    // Collected rather than added as they are built, so they can go on in name
    // order: that is the order Hasura answers introspection in, and it is the
    // order a client diffing two schemas, or a generator writing its types
    // out, gets a stable answer from.
    let mut roots: Vec<(String, Field)> = Vec::new();

    for field in &generated.query_fields {
        let table_name = field.table_name.clone();
        let schema_name = field.schema_name.clone();
        let type_name = field.type_name.clone();
        let local_type_name = field.local_type_name.clone();
        let is_by_pk = field.is_by_pk;
        let pk_columns = field.pk_columns.clone();
        let return_type = graphql_type_ref(&field.return_type);

        let spec_type_name = local_type_name.clone();
        let spec = Arc::new(QueryFieldSpec {
            schema_name,
            table_name,
            type_name,
            is_by_pk,
            pk_columns: pk_columns.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: None,
        });

        let mut gql_field = Field::new(&field.name, return_type, move |ctx| {
            let spec = Arc::clone(&spec);
            FieldFuture::new(async move { resolve_query(&ctx, &spec).await })
        });

        // Add standard query arguments
        gql_field = match is_by_pk {
            false => with_row_arguments(gql_field, &spec_type_name),
            true => with_key_arguments(
                gql_field,
                &field.schema_name,
                &field.table_name,
                &pk_columns,
                names.as_ref(),
            ),
        };

        if let Some(desc) = &field.description {
            gql_field = gql_field.description(desc);
        }

        // A table this role may count and not read has no row type, so the
        // list root that would answer with one is not built. The entry is
        // still here for the aggregate root below, which is what such a role
        // was granted. Nor is one its `query_root_fields` leaves out.
        if field.rows && field.exposed.query {
            roots.push((field.name.clone(), gql_field));
        }

        // The same rows, with numbers about them. Same arguments as the list
        // field, because `author_aggregate(where: ...)` counts the set the
        // filter describes, not the whole table.
        //
        // Not built at all for a role whose permission withholds it: counting
        // rows is a way of learning about them, so it is granted separately
        // from reading them and refused by absence rather than at execution.
        if !is_by_pk && field.aggregates && field.aggregate_exposed.query {
            let agg_spec = Arc::new(AggregateSpec {
                schema_name: field.schema_name.clone(),
                table_name: field.table_name.clone(),
                type_name: field.type_name.clone(),
                max_rows,
                relationships: Arc::clone(&relationships),
                names: Arc::clone(&names),
                call: None,
            });
            let aggregate_field_name = field.aggregate_name.clone().unwrap_or_else(|| {
                crate::schema::aggregate::aggregate_type_name(&field.local_type_name)
            });
            let aggregate_field_name_for_sorting = aggregate_field_name.clone();
            let mut agg_field = Field::new(
                aggregate_field_name,
                TypeRef::named_nn(crate::schema::aggregate::aggregate_type_name(
                    &field.local_type_name,
                )),
                move |ctx| {
                    let agg_spec = Arc::clone(&agg_spec);
                    FieldFuture::new(async move { resolve_aggregate(&ctx, &agg_spec).await })
                },
            );
            agg_field = with_row_arguments_named(agg_field, &spec_type_name, field.rows);
            agg_field = match field.aggregate_description.as_deref() {
                Some("") => agg_field,
                Some(given) => agg_field.description(given),
                None => agg_field.description(format!(
                    "fetch aggregated fields from the table: \"{}\"",
                    field.table_name
                )),
            };
            roots.push((aggregate_field_name_for_sorting, agg_field));
        }
    }

    roots.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut query = Object::new(root_name);
    // A GraphQL object may not have no fields, so a schema that exposes no
    // table needs something on its query root. Hasura puts a placeholder there
    // and calls it this; a client that reaches it has nothing to read.
    if roots.is_empty() {
        return query.field(
            Field::new("no_queries_available", TypeRef::named("String"), |_| {
                FieldFuture::new(async move { Ok(None::<Value>) })
            })
            .description("There are no queries available to the current role."),
        );
    }
    for (_, field) in roots {
        query = query.field(field);
    }

    query
}

/// One document operator: its name, and the type its columns are given.
type JsonbOperator = (&'static str, fn() -> TypeRef);

/// What a document column may be told to do, and what each is told with.
///
/// `_append` and `_prepend` take another document; `_delete_key` takes a key;
/// `_delete_elem` takes an index into an array; `_delete_at_path` takes the
/// path to what is being removed. The shapes are per operator rather than per
/// column, which is why one input type per operator says all of it.
const JSONB_OPERATORS: &[JsonbOperator] = &[
    ("_append", || TypeRef::named("jsonb")),
    ("_delete_at_path", || TypeRef::named_nn_list("String")),
    ("_delete_elem", || TypeRef::named("Int")),
    ("_delete_key", || TypeRef::named("String")),
    ("_prepend", || TypeRef::named("jsonb")),
];

/// The name of the input holding one document operator's columns.
fn jsonb_operator_input(type_name: &str, operator: &str) -> String {
    format!("{}{}_input", type_name, operator)
}

/// Add the operators an update may be written with.
///
/// All optional, and at least one required -- which GraphQL cannot express, so
/// the resolver says so instead of the schema. Making `_set` non-null would
/// have been expressible and wrong: an update that only increments a counter
/// never sends one.
fn with_update_operators(
    field: Field,
    base_name: &str,
    has_numeric: bool,
    has_jsonb: bool,
) -> Field {
    let mut field = field;
    // A table with no document column is not offered the document operators:
    // there is nothing there to append to.
    if has_jsonb {
        for (operator, _) in JSONB_OPERATORS {
            field = field.argument(InputValue::new(
                *operator,
                TypeRef::named(jsonb_operator_input(base_name, operator)),
            ));
        }
    }
    if has_numeric {
        field = field.argument(InputValue::new(
            "_inc",
            TypeRef::named(format!("{}_inc_input", base_name)),
        ));
    }
    field.argument(InputValue::new(
        "_set",
        TypeRef::named(format!("{}_set_input", base_name)),
    ))
}

/// Create the Mutation type with all mutation fields.
/// Which columns a write may name, and so which of its inputs exist.
///
/// One definition, called both where the inputs are registered and where the
/// arguments naming them are declared. They used to agree by coincidence --
/// both read the object type's fields -- and stopped the moment a write input
/// began following its own permission. An argument naming a type nobody
/// registered is a schema async-graphql refuses to build, which costs a role
/// every field it has over the one it cannot use.
fn write_fields<'a>(
    object: &'a crate::schema::object::TableObjectType,
    names: &crate::names::NameOverrides,
    role: Option<&str>,
    verb: crate::role::Verb,
) -> Vec<&'a crate::schema::object::GraphQLField> {
    let granted =
        role.and_then(|role| names.permissions(&object.table.schema, &object.table.name, role));
    let allowed = match role {
        None => None,
        // A role without the grant may write no column under it. That is not
        // the same as a grant that names none in particular, and reading it
        // as one listed every column in the `_update_column` of a role with
        // no update permission: each of them refused only when used.
        Some(_) => match granted.and_then(|granted| granted.write_columns(verb)) {
            None => return Vec::new(),
            some => some,
        },
    };
    // A column the permission fills in is not one the role is asked for.
    // Offered, whatever was sent for it was dropped without a word, and a
    // client that set `owner_id` was told the write went as written.
    let preset = granted.and_then(|granted| match verb {
        crate::role::Verb::Insert => granted.insert.as_ref().map(|p| &p.set),
        crate::role::Verb::Update => granted.update.as_ref().map(|p| &p.set),
        crate::role::Verb::Select | crate::role::Verb::Delete => None,
    });
    object
        .writable_fields
        .iter()
        .filter(|field| {
            let column = table_column_for(names, &object.table, &field.name);
            // A column PostgreSQL generates always is not one a write may
            // name. Leaving it in the input type moved the refusal to the
            // database, which answers `cannot insert a non-DEFAULT value into
            // column "id"` and has by then forgotten which argument the value
            // came from. Out of the type, the walk over the request says
            // `field 'id' not found in type: 'author_insert_input'` and can
            // still point at it.
            object
                .table
                .get_column(column)
                .is_some_and(|c| !c.always_generated)
                && allowed.is_none_or(|set| set.allows(column))
                && preset.is_none_or(|set| !set.contains_key(column))
                // And by the database's grant for the same verb, where this
                // schema is of a role that has one.
                && names.database_allows(&object.table.schema, &object.table.name, verb, column)
        })
        .collect()
}

/// Whether the database lets a column be read by the statement that writes it,
/// which `count = count + 1` does and `count = 1` does not.
fn reads_what_it_writes(
    names: &crate::names::NameOverrides,
    table: &postrust_core::schema_cache::Table,
    field: &crate::schema::object::GraphQLField,
) -> bool {
    names.database_allows(
        &table.schema,
        &table.name,
        crate::role::Verb::Select,
        table_column_for(names, table, &field.name),
    )
}

/// Whether a type has an `_inc_input` and a set of document operator inputs.
fn update_inputs(
    object: &crate::schema::object::TableObjectType,
    names: &crate::names::NameOverrides,
    role: Option<&str>,
) -> (bool, bool) {
    let mut fields = write_fields(object, names, role, crate::role::Verb::Update);
    fields.retain(|field| reads_what_it_writes(names, &object.table, field));
    (
        fields
            .iter()
            .any(|f| crate::schema::aggregate::is_incrementable(&f.graphql_type)),
        fields
            .iter()
            .any(|f| matches!(&f.graphql_type, crate::types::GraphQLType::Json)),
    )
}

fn create_mutation_type(
    generated: &GeneratedSchema,
    root_name: &str,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    type_names: Arc<HashMap<(String, String), String>>,
    names: Arc<crate::names::NameOverrides>,
    max_rows: Option<i64>,
    role: Option<&str>,
) -> Object {
    let mut mutation = Object::new(root_name);
    // In name order, for the reason the query root is: see there.
    let mut roots: Vec<(String, Field)> = Vec::new();

    // Only a table with a unique constraint has a conflict to name, and only
    // those got the types for it.
    // Which tables have something to add to, and which have a document to
    // operate on. Read from what was registered above rather than worked out
    // again from the object types: the second answer is the one that can
    // drift, and drifting means an argument naming a type that is not there.
    let mut has_numeric_column: HashSet<String> = HashSet::new();
    let mut has_jsonb_column: HashSet<String> = HashSet::new();
    for object in generated.object_types.values() {
        let (numeric, jsonb) = update_inputs(object, &names, role);
        if numeric {
            has_numeric_column.insert(object.local_name.clone());
        }
        if jsonb {
            has_jsonb_column.insert(object.local_name.clone());
        }
    }

    let has_conflict_target: HashSet<String> = generated
        .object_types
        .iter()
        .filter(|(_, object)| !object.table.unique_constraints.is_empty())
        .map(|(_, object)| object.local_name.clone())
        .collect();

    for field in &generated.mutation_fields {
        let table_name = field.table_name.clone();
        let schema_name = field.schema_name.clone();
        let mutation_type = field.mutation_type;
        let pk_columns = field.pk_columns.clone();
        let return_type = graphql_type_ref(&field.return_type);

        // The table's own type name, which is what its boolean expression is
        // named after. A bulk mutation returns `[author!]!` and a by-key one
        // returns `author`; both name the same table.
        let where_type = field.local_type_name.clone();

        let resolver_pk_columns = pk_columns.clone();
        let field_relationships = Arc::clone(&relationships);
        let field_type_names = Arc::clone(&type_names);
        let field_names = Arc::clone(&names);
        let mut gql_field = Field::new(&field.name, return_type, move |ctx| {
            let table_name = table_name.clone();
            let schema_name = schema_name.clone();
            let pk_columns = resolver_pk_columns.clone();
            let relationships = Arc::clone(&field_relationships);
            let type_names = Arc::clone(&field_type_names);
            let names = Arc::clone(&field_names);
            FieldFuture::new(async move {
                resolve_mutation(
                    &ctx,
                    &schema_name,
                    &table_name,
                    mutation_type,
                    &pk_columns,
                    &relationships,
                    &type_names,
                    &names,
                    max_rows,
                )
                .await
            })
        });

        // Add mutation-specific arguments.
        //
        // A by-PK mutation takes the key columns rather than a `where` object:
        // it is meant to address exactly one row, and accepting `where` made it
        // an ordinary bulk mutation that happened to return the first result.
        match mutation_type {
            MutationType::Insert | MutationType::InsertOne => {
                let insert_input = format!("{}_insert_input", where_type);
                gql_field = if mutation_type == MutationType::Insert {
                    gql_field.argument(InputValue::new(
                        "objects",
                        TypeRef::named_nn_list_nn(&insert_input),
                    ))
                } else {
                    // A single insert takes `object`, not a one-element
                    // `objects`.
                    gql_field.argument(InputValue::new("object", TypeRef::named_nn(&insert_input)))
                };
                if has_conflict_target.contains(&where_type) {
                    gql_field = gql_field.argument(InputValue::new(
                        "on_conflict",
                        TypeRef::named(format!("{}_on_conflict", where_type)),
                    ));
                }
            }
            MutationType::UpdateByPk => {
                gql_field = gql_field.argument(InputValue::new(
                    "pk_columns",
                    TypeRef::named_nn(format!("{}_pk_columns_input", where_type)),
                ));
                gql_field = with_update_operators(
                    gql_field,
                    &where_type,
                    has_numeric_column.contains(&where_type),
                    has_jsonb_column.contains(&where_type),
                );
            }
            MutationType::Update => {
                gql_field = gql_field.argument(InputValue::new(
                    "where",
                    TypeRef::named_nn(crate::input::bool_exp::bool_exp_type_name(&where_type)),
                ));
                gql_field = with_update_operators(
                    gql_field,
                    &where_type,
                    has_numeric_column.contains(&where_type),
                    has_jsonb_column.contains(&where_type),
                );
            }
            MutationType::UpdateMany => {
                gql_field = gql_field.argument(InputValue::new(
                    "updates",
                    TypeRef::named_nn_list_nn(format!("{}_updates", where_type)),
                ));
            }
            MutationType::DeleteByPk => {
                for (col_name, pg_type) in &pk_columns {
                    gql_field = gql_field.argument(InputValue::new(
                        names
                            .column(&field.schema_name, &field.table_name, col_name)
                            .unwrap_or(col_name),
                        TypeRef::named_nn(exposed_pk_argument_type(
                            names.as_ref(),
                            &field.schema_name,
                            &field.table_name,
                            col_name,
                            pg_type,
                        )),
                    ));
                }
            }
            MutationType::Delete => {
                // Required, as it is on an update: a delete with no predicate
                // is a delete of the whole table, and this refused one at
                // execution while the schema said it was a query worth
                // writing. Saying so in the type is what Hasura does, and it
                // is what a client's own tooling can catch before the request
                // is sent.
                gql_field = gql_field.argument(InputValue::new(
                    "where",
                    TypeRef::named_nn(crate::input::bool_exp::bool_exp_type_name(&where_type)),
                ));
            }
        }

        if let Some(desc) = &field.description {
            gql_field = gql_field.description(desc);
        }

        roots.push((field.name.clone(), gql_field));
    }

    roots.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (_, field) in roots {
        mutation = mutation.field(field);
    }

    mutation
}

/// Create the Subscription type: the query root, answered again on change.
///
/// A subscription here is a **live query**. It carries the same fields the
/// query root does, takes the same arguments, and answers with the same rows
/// -- the difference is that the answer is sent again whenever it stops being
/// true. That is the contract a client generated against Hasura expects, and
/// the reason its `subscription_root` is a mirror of its `query_root`.
///
/// What wakes it is this server's own: a trigger publishes on the changed
/// table and the query is read again, which costs nothing while nothing is
/// written and answers in milliseconds when something is. A trigger cannot
/// see everything a query can -- a view has none, an embedded row may live in
/// a table that carries none, and `where: {expires_at: {_lt: "now()"}}`
/// changes with no write at all -- so a slow refresh runs beside it and
/// closes exactly those gaps. Polling alone is what Hasura does, and it pays
/// for every subscriber every tick whether or not anything happened.
fn create_subscription_type(
    generated: &GeneratedSchema,
    root_name: &str,
    max_rows: Option<i64>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
    refresh: std::time::Duration,
    // From extensions, already checked against the names below.
    extra: Vec<(String, SubscriptionField)>,
) -> Subscription {
    let mut roots: Vec<(String, SubscriptionField)> = extra;

    for field in &generated.query_fields {
        let spec_type_name = field.local_type_name.clone();
        let pk_columns = field.pk_columns.clone();
        let is_by_pk = field.is_by_pk;
        let return_type = graphql_type_ref(&field.return_type);
        let watched = vec![crate::subscription::table_channel_name(
            &field.schema_name,
            &field.table_name,
        )];

        let spec = Arc::new(QueryFieldSpec {
            schema_name: field.schema_name.clone(),
            table_name: field.table_name.clone(),
            type_name: field.type_name.clone(),
            is_by_pk,
            pk_columns: pk_columns.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: None,
        });

        let mut gql_field = SubscriptionField::new(&field.name, return_type, move |ctx| {
            let spec = Arc::clone(&spec);
            let watched = watched.clone();
            SubscriptionFieldFuture::new(async move {
                let wake = wake_on(&ctx, &watched, refresh).await;
                Ok(live(ctx, LiveSource::Rows(spec), wake))
            })
        });

        gql_field = match is_by_pk {
            false => with_row_arguments(gql_field, &spec_type_name),
            true => with_key_arguments(
                gql_field,
                &field.schema_name,
                &field.table_name,
                &pk_columns,
                names.as_ref(),
            ),
        };
        if let Some(desc) = &field.description {
            gql_field = gql_field.description(desc);
        }
        // No row type, no root that answers with one -- see the query root.
        // `subscription_root_fields` is this root's own list.
        if field.rows && field.exposed.subscription {
            roots.push((field.name.clone(), gql_field));
        }

        // The same rows as a stream: past a cursor, a batch at a time. Hasura's
        // `<table>_stream`, with its arguments.
        if let Some((columns, stream_name)) =
            stream_columns(generated, field, names.as_ref()).zip(field.stream_name.clone())
        {
            let stream_spec = Arc::new(QueryFieldSpec {
                schema_name: field.schema_name.clone(),
                table_name: field.table_name.clone(),
                type_name: field.type_name.clone(),
                is_by_pk: false,
                pk_columns: Vec::new(),
                max_rows,
                relationships: Arc::clone(&relationships),
                names: Arc::clone(&names),
                call: None,
            });
            let stream_watched = vec![crate::subscription::table_channel_name(
                &field.schema_name,
                &field.table_name,
            )];
            let stream_field = SubscriptionField::new(
                &stream_name,
                TypeRef::named_nn_list_nn(&field.type_name),
                move |ctx| {
                    let spec = Arc::clone(&stream_spec);
                    let watched = stream_watched.clone();
                    let columns = columns.clone();
                    SubscriptionFieldFuture::new(async move {
                        let cursor = StreamCursor::from_arguments(&ctx, &spec, &columns)?;
                        let wake = wake_on(&ctx, &watched, refresh).await;
                        Ok(live(ctx, LiveSource::Stream(spec, cursor), wake))
                    })
                },
            )
            .argument(InputValue::new("batch_size", TypeRef::named_nn("Int")))
            .argument(InputValue::new(
                "cursor",
                TypeRef::named_list_nn(stream_cursor_input_name(&spec_type_name)),
            ))
            .argument(InputValue::new(
                "where",
                TypeRef::named(crate::input::bool_exp::bool_exp_type_name(&spec_type_name)),
            ))
            .description(format!(
                "fetch data from the table in a streaming manner: \"{}\"",
                field.table_name
            ));
            roots.push((stream_name, stream_field));
        }

        // A live query mirrors the query root, so an aggregate the role may not
        // ask for once is not one it may ask for continuously either. What is
        // left out of one root's list alone is left out of that root alone.
        if is_by_pk || !field.aggregates || !field.aggregate_exposed.subscription {
            continue;
        }

        // The same rows, with numbers about them, watched the same way.
        let agg_spec = Arc::new(AggregateSpec {
            schema_name: field.schema_name.clone(),
            table_name: field.table_name.clone(),
            type_name: field.type_name.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: None,
        });
        let agg_watched = vec![crate::subscription::table_channel_name(
            &field.schema_name,
            &field.table_name,
        )];
        let agg_name = field.aggregate_name.clone().unwrap_or_else(|| {
            crate::schema::aggregate::aggregate_type_name(&field.local_type_name)
        });
        let mut agg_field = SubscriptionField::new(
            agg_name.clone(),
            TypeRef::named_nn(crate::schema::aggregate::aggregate_type_name(
                &field.local_type_name,
            )),
            move |ctx| {
                let agg_spec = Arc::clone(&agg_spec);
                let watched = agg_watched.clone();
                SubscriptionFieldFuture::new(async move {
                    let wake = wake_on(&ctx, &watched, refresh).await;
                    Ok(live(ctx, LiveSource::Aggregate(agg_spec), wake))
                })
            },
        );
        agg_field = with_row_arguments_named(agg_field, &spec_type_name, field.rows);
        agg_field = match field.aggregate_description.as_deref() {
            Some("") => agg_field,
            Some(given) => agg_field.description(given),
            None => agg_field.description(format!(
                "fetch aggregated fields from the table: \"{}\"",
                field.table_name
            )),
        };
        roots.push((agg_name, agg_field));
    }

    // A function of the query root is one of this root too, as in Hasura:
    // the rows it answers with, sent again when they change. What it is woken
    // by is the table those rows are of -- a function may read anything, and
    // the refresh beside the trigger is what catches the rest.
    for function in &generated.function_fields {
        if function.volatile || roots.iter().any(|(name, _)| name == &function.name) {
            continue;
        }
        let watched = vec![crate::subscription::table_channel_name(
            &function.returns_table.0,
            &function.returns_table.1,
        )];
        let spec = Arc::new(QueryFieldSpec {
            schema_name: function.returns_table.0.clone(),
            table_name: function.returns_table.1.clone(),
            type_name: function.returns.clone(),
            is_by_pk: false,
            pk_columns: Vec::new(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: Some(FunctionCall::of(function)),
        });
        let rows_watched = watched.clone();
        let mut field = SubscriptionField::new(
            &function.name,
            match function.one {
                true => TypeRef::named(&function.returns),
                false => TypeRef::named_nn_list_nn(&function.returns),
            },
            move |ctx| {
                let spec = Arc::clone(&spec);
                let watched = rows_watched.clone();
                SubscriptionFieldFuture::new(async move {
                    let wake = wake_on(&ctx, &watched, refresh).await;
                    Ok(live(ctx, LiveSource::Rows(spec), wake))
                })
            },
        );
        if !function.arguments.is_empty() {
            field = field.argument(InputValue::new("args", function_args_type(function)));
        }
        field = with_row_arguments(field, &function.local_returns);
        if let Some(description) = &function.description {
            field = field.description(description);
        }
        roots.push((function.name.clone(), field));

        let agg_name = format!("{}_aggregate", function.name);
        if !function.aggregates || roots.iter().any(|(name, _)| name == &agg_name) {
            continue;
        }
        let agg_spec = Arc::new(AggregateSpec {
            schema_name: function.returns_table.0.clone(),
            table_name: function.returns_table.1.clone(),
            type_name: function.returns.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: Some(FunctionCall::of(function)),
        });
        let mut aggregate = SubscriptionField::new(
            agg_name.clone(),
            TypeRef::named_nn(crate::schema::aggregate::aggregate_type_name(
                &function.local_returns,
            )),
            move |ctx| {
                let agg_spec = Arc::clone(&agg_spec);
                let watched = watched.clone();
                SubscriptionFieldFuture::new(async move {
                    let wake = wake_on(&ctx, &watched, refresh).await;
                    Ok(live(ctx, LiveSource::Aggregate(agg_spec), wake))
                })
            },
        );
        if !function.arguments.is_empty() {
            aggregate = aggregate.argument(InputValue::new("args", function_args_type(function)));
        }
        aggregate = with_row_arguments(aggregate, &function.local_returns).description(format!(
            "fetch aggregated fields from the table: \"{}\"",
            function.returns_table.1
        ));
        roots.push((agg_name, aggregate));
    }

    roots.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut subscription = Subscription::new(root_name);
    // A GraphQL object may not have no fields, and a schema that exposes no
    // table still has a subscription root if subscriptions are on.
    if roots.is_empty() {
        return subscription.field(SubscriptionField::new(
            "no_subscriptions_available",
            TypeRef::named("String"),
            |_| {
                SubscriptionFieldFuture::new(async move {
                    Ok(futures::stream::empty::<
                        Result<FieldValue, async_graphql::Error>,
                    >())
                })
            },
        ));
    }
    for (_, field) in roots {
        subscription = subscription.field(field);
    }
    subscription
}

/// The name of a table's stream cursor input.
fn stream_cursor_input_name(local_type_name: &str) -> String {
    format!("{}_stream_cursor_input", local_type_name)
}

/// The columns a stream of this field may keep its cursor on, as the schema
/// names them and as the table does -- or `None` where the field has no
/// stream (see [`crate::schema::QueryField::stream_name`]) or the table no
/// column to keep a cursor on.
fn stream_columns(
    generated: &GeneratedSchema,
    field: &crate::schema::QueryField,
    names: &crate::names::NameOverrides,
) -> Option<Arc<Vec<(String, String)>>> {
    field.stream_name.as_ref()?;
    let object = generated.object_types.get(&field.type_name)?;
    let mut columns: Vec<(String, String)> = object
        .table
        .columns
        .keys()
        .filter_map(|column| {
            let exposed = names
                .column(&field.schema_name, &field.table_name, column)
                .unwrap_or(column);
            object
                .fields
                .iter()
                .any(|shown| shown.name == exposed && shown.arguments.is_empty())
                .then(|| (exposed.to_string(), column.clone()))
        })
        .collect();
    columns.sort();
    (!columns.is_empty()).then(|| Arc::new(columns))
}

/// The input types the stream fields name: a cursor per table, the values it
/// may start from, and the one enum saying which way it runs.
fn stream_inputs(
    generated: &GeneratedSchema,
    names: &crate::names::NameOverrides,
) -> (Vec<InputObject>, Option<Enum>) {
    let mut inputs = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for field in &generated.query_fields {
        let Some(columns) = stream_columns(generated, field, names) else {
            continue;
        };
        if !seen.insert(field.local_type_name.clone()) {
            continue;
        }
        let Some(object) = generated.object_types.get(&field.type_name) else {
            continue;
        };
        let value_name = format!("{}_stream_cursor_value_input", field.local_type_name);
        let mut value = InputObject::new(&value_name)
            .description("Initial value of the column from where the streaming should start");
        for (exposed, _) in columns.iter() {
            if let Some(shown) = object.fields.iter().find(|shown| &shown.name == exposed) {
                value = value.field(InputValue::new(
                    exposed,
                    write_type_ref(&shown.graphql_type),
                ));
            }
        }
        inputs.push(value);
        inputs.push(
            InputObject::new(stream_cursor_input_name(&field.local_type_name))
                .description(format!(
                    "Streaming cursor of the table \"{}\"",
                    field.table_name
                ))
                .field(
                    InputValue::new("initial_value", TypeRef::named_nn(&value_name))
                        .description("Stream column input with initial value"),
                )
                .field(
                    InputValue::new("ordering", TypeRef::named("cursor_ordering"))
                        .description("cursor ordering"),
                ),
        );
    }
    let ordering = (!inputs.is_empty()).then(|| {
        Enum::new("cursor_ordering")
            .description("ordering argument of a cursor")
            .item(EnumItem::new("ASC").description("ascending ordering of the cursor"))
            .item(EnumItem::new("DESC").description("descending ordering of the cursor"))
    });
    (inputs, ordering)
}

/// What tells a live query its answer may have changed.
///
/// Every notification on the tables it reads, and a slow tick beside them.
/// Yields once per wake and never ends -- a subscription lasts as long as the
/// client holds it open.
async fn wake_on(
    ctx: &ResolverContext<'_>,
    channels: &[String],
    refresh: std::time::Duration,
) -> futures::stream::BoxStream<'static, ()> {
    use futures::StreamExt;

    let mut streams: Vec<futures::stream::BoxStream<'static, ()>> =
        Vec::with_capacity(channels.len() + 1);
    // A tick even where nothing is listening: a table with no trigger, a view,
    // and a predicate that changes with the clock all depend on it.
    streams.push(
        tokio_stream::wrappers::IntervalStream::new({
            let mut interval = tokio::time::interval(refresh);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        })
        .map(|_| ())
        .boxed(),
    );

    if let Ok(broker_arc) = ctx.data::<Arc<RwLock<Option<NotifyBroker>>>>() {
        let guard = broker_arc.read().await;
        if let Some(broker) = guard.as_ref() {
            for channel in channels {
                // `subscribe_or_create` rather than `subscribe`: a table whose
                // trigger was never installed has no channel, and a live query
                // on it is answered by the refresh rather than refused.
                streams.push(
                    broker
                        .subscribe_or_create(channel)
                        .await
                        .map(|_| ())
                        .boxed(),
                );
            }
        }
    }

    futures::stream::select_all(streams).boxed()
}

/// What a live query reads each time it is woken.
///
/// An enum rather than a closure because the answer borrows the context it is
/// read from, and a closure returning a future that borrows its argument is
/// not something a bound can say.
enum LiveSource {
    Rows(Arc<QueryFieldSpec>),
    Aggregate(Arc<AggregateSpec>),
    /// Not a live query: see [`StreamCursor`].
    Stream(Arc<QueryFieldSpec>, StreamCursor),
}

/// Read one answer, and the value to compare it against the last one by.
async fn read_live<'a>(
    ctx: &ResolverContext<'a>,
    source: &LiveSource,
) -> Result<(serde_json::Value, Option<FieldValue<'a>>), async_graphql::Error> {
    match source {
        LiveSource::Rows(spec) => {
            let rows = query_rows(ctx, spec).await?;
            Ok((
                serde_json::Value::Array(rows.clone()),
                rows_as_field_value(rows, spec.one_row()),
            ))
        }
        LiveSource::Aggregate(spec) => {
            let value = aggregate_value(ctx, spec).await?;
            let seen = serde_json::to_value(&value).unwrap_or_default();
            Ok((seen, Some(FieldValue::value(value))))
        }
        LiveSource::Stream(spec, cursor) => {
            let rows = query_rows_joined(ctx, spec, None, Some(cursor)).await?.0;
            Ok((
                serde_json::Value::Array(rows.clone()),
                rows_as_field_value(rows, false),
            ))
        }
    }
}

/// A live query: the answer now, and the answer again each time it changes.
///
/// The first item is sent as soon as the client subscribes, which is what
/// makes this a query rather than a feed -- there is no window in which the
/// client knows nothing. After that, `answer` is read again on every wake and
/// sent only when what came back is not what was sent last: a write that
/// changes a row the subscription does not select is a wake and not a message.
fn live<'a>(
    ctx: ResolverContext<'a>,
    source: LiveSource,
    wake: futures::stream::BoxStream<'static, ()>,
) -> impl futures::Stream<Item = Result<FieldValue<'a>, async_graphql::Error>> + Send + 'a {
    use futures::StreamExt;

    struct Live<'a> {
        ctx: ResolverContext<'a>,
        source: LiveSource,
        wake: futures::stream::BoxStream<'static, ()>,
        sent: Option<serde_json::Value>,
        started: bool,
        /// An error has been sent, and the subscription ends after it.
        failed: bool,
        /// A stream's last batch was full, so there may be more to read now
        /// rather than at the next wake.
        more: bool,
        /// Counts this subscription as open for as long as its stream lives.
        _active: crate::subscription::ActiveSubscription,
    }

    futures::stream::unfold(
        Live {
            ctx,
            source,
            wake,
            sent: None,
            started: false,
            failed: false,
            more: false,
            _active: crate::subscription::ActiveSubscription::open(),
        },
        |mut live: Live<'a>| async move {
            if live.failed {
                return None;
            }
            loop {
                if live.started && !live.more {
                    live.wake.next().await?;
                }
                live.started = true;
                live.more = false;
                let read = read_live(&live.ctx, &live.source).await;
                match read {
                    // An error ends the subscription: the client asked
                    // something that cannot be answered, and answering it
                    // again on the next tick would only repeat that. It is
                    // sent first, though -- ending on it unsent, as a
                    // `take_while(is_ok)` here once did, answers a refused
                    // subscription with a bare `complete` that reads exactly
                    // like one that finished.
                    Err(e) => {
                        live.failed = true;
                        return Some((Err(e), live));
                    }
                    Ok((seen, value)) => {
                        // A stream sends what is past its cursor and moves
                        // the cursor there; with nothing past it, there is
                        // nothing to send.
                        if let LiveSource::Stream(spec, cursor) = &mut live.source {
                            let rows = seen.as_array().map(Vec::as_slice).unwrap_or_default();
                            let Some(last) = rows.last() else {
                                continue;
                            };
                            // Full is what the read could answer with, which
                            // a ceiling makes less than the batch asked for.
                            let full = live
                                .ctx
                                .data::<GraphQLContext>()
                                .ok()
                                .and_then(|gql_ctx| spec.row_ceiling(gql_ctx))
                                .map_or(cursor.batch, |ceiling| ceiling.min(cursor.batch));
                            live.more = rows.len() as i64 >= full;
                            match last.get(&cursor.field) {
                                Some(value) if !value.is_null() => cursor.after = value.clone(),
                                // A null sorts past every value: nothing can
                                // come after it, and reading on from the same
                                // place would send this batch again.
                                _ => {
                                    live.failed = true;
                                }
                            }
                            let value = value.unwrap_or_else(|| FieldValue::value(Value::Null));
                            return Some((Ok(value), live));
                        }
                        if live.sent.as_ref() == Some(&seen) {
                            continue;
                        }
                        live.sent = Some(seen);
                        // An absent row cannot be yielded as one: the
                        // library resolves what a stream yields as a value
                        // that is there, and a null resolved as a row is
                        // "non-null types require a return value" at its
                        // first non-null field -- an error, which also ends
                        // the subscription. So the absence is noted where
                        // [`AbsentRow`] finds it, and the answer that goes
                        // out is the `{"task_by_pk": null}` it stands for.
                        // The subscription goes on: the row may yet be there.
                        let value = match value {
                            Some(value) => value,
                            None => {
                                let field = live.ctx.field();
                                let key = field.alias().unwrap_or_else(|| field.name());
                                if let Ok(gql_ctx) = live.ctx.data::<GraphQLContext>() {
                                    if let Ok(mut absent) = gql_ctx.absent_row.lock() {
                                        *absent = Some(key.to_string());
                                    }
                                }
                                FieldValue::value(Value::Null)
                            }
                        };
                        return Some((Ok(value), live));
                    }
                }
            }
        },
    )
}

/// Everything a query field's resolver needs about the field it serves.
struct QueryFieldSpec {
    schema_name: String,
    table_name: String,
    type_name: String,
    is_by_pk: bool,
    pk_columns: Vec<(String, String)>,
    max_rows: Option<i64>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
    /// Set where the rows come from a function rather than from the table
    /// itself. Everything else about reading them is the same.
    call: Option<Arc<FunctionCall>>,
}

impl QueryFieldSpec {
    /// Whether the field is one row or null rather than a list: a row asked
    /// for by its key, or what a function returning one row returns.
    fn one_row(&self) -> bool {
        self.is_by_pk || self.call.as_ref().is_some_and(|call| call.one)
    }

    /// The most rows one read answers with, whatever was asked for.
    ///
    /// The permission's ceiling is one more of the configured one's kind, so
    /// the smaller wins, and a request naming no limit takes it as its own.
    fn row_ceiling(&self, gql_ctx: &GraphQLContext) -> Option<i64> {
        let granted = permission_limit(
            &gql_ctx.caller(),
            self.names.as_ref(),
            &self.schema_name,
            &self.table_name,
        );
        match (self.max_rows, granted) {
            (Some(configured), Some(granted)) => Some(configured.min(granted)),
            (only, None) | (None, only) => only,
        }
    }
}

/// Everything `_entities` needs to resolve a representation to a table row.
#[derive(Clone)]
struct EntityLookup {
    schema_name: String,
    table_name: String,
    type_name: String,
    key_columns: Vec<EntityKeyColumn>,
    row_column_types: HashMap<String, String>,
}

#[derive(Clone)]
struct EntityKeyColumn {
    field_name: String,
    column_name: String,
    pg_type: String,
    explicit_id: bool,
}

/// The federation entity resolver's immutable schema view.
struct EntityResolverState {
    entities: HashMap<String, EntityLookup>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
    max_rows: Option<i64>,
}

impl EntityResolverState {
    fn new(
        generated: &GeneratedSchema,
        relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
        names: Arc<crate::names::NameOverrides>,
        max_rows: Option<i64>,
    ) -> Self {
        let mut entities = HashMap::new();
        for (type_name, entity) in &generated.federation_entities {
            let Some(object) = generated.object_types.get(type_name) else {
                continue;
            };
            let mut key_columns = Vec::with_capacity(entity.key_fields.len());
            for field_name in &entity.key_fields {
                let column_name = names
                    .column_source(&object.table.schema, &object.table.name, field_name)
                    .unwrap_or(field_name);
                let Some(column) = object.table.get_column(column_name) else {
                    continue;
                };
                key_columns.push(EntityKeyColumn {
                    field_name: field_name.clone(),
                    column_name: column.name.clone(),
                    pg_type: column.nominal_type.clone(),
                    explicit_id: matches!(
                        names.column_type(&object.table.schema, &object.table.name, &column.name),
                        Some(crate::types::GraphQLType::Id)
                    ),
                });
            }
            if key_columns.len() != entity.key_fields.len() {
                continue;
            }
            entities.insert(
                type_name.clone(),
                EntityLookup {
                    schema_name: object.table.schema.clone(),
                    table_name: object.table.name.clone(),
                    type_name: type_name.clone(),
                    key_columns,
                    row_column_types: exposed_column_types(&object.table, names.as_ref()),
                },
            );
        }
        Self {
            entities,
            relationships,
            names,
            max_rows,
        }
    }
}

struct EntityRepresentation {
    index: usize,
    type_name: String,
    values: serde_json::Map<String, serde_json::Value>,
}

/// Fields selected for one concrete member of the federation `_Entity` union.
///
/// `SelectionField::selection_set()` expands every fragment but does not apply
/// its type condition. Keep a parallel applicability list while walking the
/// raw selection tree, then use it to retain only the fields meant for this
/// entity type.
fn entity_field_applicability(
    selection_set: &SelectionSet,
    fragments: &HashMap<Name, Positioned<FragmentDefinition>>,
    type_name: &str,
) -> Vec<bool> {
    fn condition_matches(condition: Option<&Positioned<TypeCondition>>, type_name: &str) -> bool {
        condition.is_none_or(|condition| {
            let condition = condition.node.on.node.as_str();
            condition == type_name || condition == "_Entity"
        })
    }

    fn collect(
        selection_set: &SelectionSet,
        fragments: &HashMap<Name, Positioned<FragmentDefinition>>,
        type_name: &str,
        parent_matches: bool,
        applicability: &mut Vec<bool>,
    ) {
        for selection in &selection_set.items {
            match &selection.node {
                Selection::Field(_) => applicability.push(parent_matches),
                Selection::FragmentSpread(spread) => {
                    let Some(fragment) = fragments.get(&spread.node.fragment_name.node) else {
                        continue;
                    };
                    collect(
                        &fragment.node.selection_set.node,
                        fragments,
                        type_name,
                        parent_matches
                            && condition_matches(Some(&fragment.node.type_condition), type_name),
                        applicability,
                    );
                }
                Selection::InlineFragment(fragment) => collect(
                    &fragment.node.selection_set.node,
                    fragments,
                    type_name,
                    parent_matches
                        && condition_matches(fragment.node.type_condition.as_ref(), type_name),
                    applicability,
                ),
            }
        }
    }

    let mut applicability = Vec::new();
    collect(
        selection_set,
        fragments,
        type_name,
        true,
        &mut applicability,
    );
    applicability
}

fn entity_selection_fields<'ctx, 'a>(
    ctx: &'ctx ResolverContext<'a>,
    type_name: &str,
) -> Vec<SelectionField<'ctx>> {
    let applicability = entity_field_applicability(
        &ctx.ctx.item.node.selection_set.node,
        &ctx.ctx.query_env.fragments,
        type_name,
    );
    let fields: Vec<_> = ctx.field().selection_set().collect();
    debug_assert_eq!(fields.len(), applicability.len());
    fields
        .into_iter()
        .zip(applicability)
        .filter_map(|(field, applies)| applies.then_some(field))
        .collect()
}

async fn resolve_entities<'a>(
    ctx: &ResolverContext<'a>,
    state: &EntityResolverState,
) -> Result<Option<FieldValue<'a>>, async_graphql::Error> {
    let representations = ctx.args.try_get("representations")?.list()?;
    let mut grouped: HashMap<String, Vec<EntityRepresentation>> = HashMap::new();
    let mut count = 0;
    for (index, representation) in representations.iter().enumerate() {
        count += 1;
        let value = accessor_to_json(&representation);
        let serde_json::Value::Object(values) = value else {
            return Err(async_graphql::Error::new(
                "entity representation must be an object",
            ));
        };
        let type_name = values
            .get("__typename")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                async_graphql::Error::new("entity representation is missing __typename")
            })?
            .to_string();
        grouped
            .entry(type_name.clone())
            .or_default()
            .push(EntityRepresentation {
                index,
                type_name,
                values,
            });
    }

    let mut resolved: Vec<Option<FieldValue<'a>>> =
        std::iter::repeat_with(|| None).take(count).collect();
    for (type_name, representations) in grouped {
        let lookup = state.entities.get(&type_name).ok_or_else(|| {
            async_graphql::Error::new(format!("unknown federation entity \"{}\"", type_name))
        })?;
        let rows = resolve_entity_group(ctx, lookup, &representations, state).await?;
        for (ordinality, representation) in representations.into_iter().enumerate() {
            resolved[representation.index] = Some(match &rows[ordinality] {
                Some(row) => FieldValue::value(json_to_value(row.clone()))
                    .with_type(representation.type_name),
                None => FieldValue::NULL,
            });
        }
    }

    Ok(Some(FieldValue::list(resolved.into_iter().map(|value| {
        value.expect("every representation was resolved or errored")
    }))))
}

async fn resolve_entity_group(
    ctx: &ResolverContext<'_>,
    lookup: &EntityLookup,
    representations: &[EntityRepresentation],
    state: &EntityResolverState,
) -> Result<Vec<Option<serde_json::Value>>, async_graphql::Error> {
    if representations.is_empty() {
        return Ok(Vec::new());
    }

    let pool = ctx.data::<PgPool>()?;
    let gql_ctx = ctx.data::<GraphQLContext>()?;
    let mut bound_values = Vec::new();
    let mut value_rows = Vec::with_capacity(representations.len());
    for (ordinality, representation) in representations.iter().enumerate() {
        let normalized_values = normalized_entity_key_values(
            &representation.values,
            &lookup.key_columns,
            &lookup.type_name,
        )?;
        let mut values = Vec::with_capacity(lookup.key_columns.len() + 1);
        for (key_column, value) in lookup.key_columns.iter().zip(normalized_values) {
            values.push(format!(
                "${}::{}",
                bound_values.len() + 1,
                key_column.pg_type
            ));
            bound_values.push(value);
        }
        values.push(ordinality.to_string());
        value_rows.push(format!("({})", values.join(", ")));
    }

    let representation_alias = "pgrst_entity_representation";
    let ordinality_column = "pgrst_entity_ordinality";
    let key_aliases: Vec<String> = (0..lookup.key_columns.len())
        .map(|index| format!("pgrst_entity_key_{index}"))
        .collect();
    let mut representation_columns: Vec<String> = key_aliases
        .iter()
        .map(|column| postrust_sql::escape_ident(column))
        .collect();
    representation_columns.push(postrust_sql::escape_ident(ordinality_column));
    let representations_sql = format!(
        "(VALUES {}) AS {} ({})",
        value_rows.join(", "),
        postrust_sql::escape_ident(representation_alias),
        representation_columns.join(", ")
    );
    let key_predicate = lookup
        .key_columns
        .iter()
        .zip(&key_aliases)
        .map(|(key_column, key_alias)| {
            format!(
                "{}.{} = {}.{}",
                postrust_sql::escape_ident(READ_ROW),
                postrust_sql::escape_ident(&key_column.column_name),
                postrust_sql::escape_ident(representation_alias),
                postrust_sql::escape_ident(key_alias)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut where_sql = format!(" WHERE ({key_predicate})");

    let permission = permission_predicate(
        &gql_ctx.caller(),
        state.names.as_ref(),
        &lookup.schema_name,
        &lookup.table_name,
    )?;
    if let Some(predicate) = permission {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let cache = guard
            .as_ref()
            .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
        let scope = WhereScope::table(
            &lookup.schema_name,
            &lookup.table_name,
            &lookup.type_name,
            state.names.as_ref(),
        )
        .under_alias(READ_ROW)
        .with_resolution(cache, state.relationships.as_ref())
        .for_caller(gql_ctx.caller());
        let (filter_sql, filter_values) =
            build_where_clause(Some(&predicate), bound_values.len() + 1, &scope)?;
        if !filter_sql.is_empty() {
            where_sql = format!(
                "{} AND ({})",
                where_sql,
                filter_sql.trim_start_matches("WHERE ")
            );
            bound_values.extend(filter_values);
        }
    }

    let source = format!(
        "{}.{} AS {}",
        postrust_sql::escape_ident(&lookup.schema_name),
        postrust_sql::escape_ident(&lookup.table_name),
        postrust_sql::escape_ident(READ_ROW)
    );
    let source_rows = format!(
        "SELECT {} FROM {}{}",
        state
            .names
            .row_columns(&lookup.schema_name, &lookup.table_name, Some(READ_ROW)),
        source,
        where_sql
    );
    let mut projection = {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        guard
            .as_ref()
            .and_then(|cache| {
                cache.get_table(&postrust_core::api_request::QualifiedIdentifier::new(
                    &lookup.schema_name,
                    &lookup.table_name,
                ))
            })
            .and_then(|table| rename_projection(table, "src", state.names.as_ref()))
            .unwrap_or_else(|| "src.*".to_string())
    };
    let projected_rows = {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let cache = guard
            .as_ref()
            .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
        let table = cache.get_table(&postrust_core::api_request::QualifiedIdentifier::new(
            &lookup.schema_name,
            &lookup.table_name,
        ));
        let selected_fields = entity_selection_fields(ctx, &lookup.type_name);
        let mut param_idx = bound_values.len() + 1;
        let computed = match table {
            Some(table) => computed_projections(
                table,
                selected_fields.iter().copied(),
                "src",
                state.names.as_ref(),
                cache,
                &mut param_idx,
                &mut bound_values,
            )?,
            None => Vec::new(),
        };
        let embeds = build_embed_expressions(
            &gql_ctx.caller(),
            cache,
            state.relationships.as_ref(),
            &lookup.type_name,
            "src",
            selected_fields,
            state.max_rows,
            &mut 0,
            &mut param_idx,
            &mut bound_values,
            state.names.as_ref(),
        )?;
        for expression in &computed {
            projection.push_str(", ");
            projection.push_str(expression);
        }
        for (field_name, expression) in &embeds {
            projection.push_str(", ");
            projection.push_str(expression);
            projection.push_str(" AS ");
            projection.push_str(&postrust_sql::escape_ident(field_name));
        }
        format!("SELECT {} FROM ({}) AS src", projection, source_rows)
    };
    // PostgreSQL decides whether an entity key matches. Carry the input's
    // ordinal through that same query instead of reconstructing a key from
    // row JSON: PostgreSQL-equivalent spellings (UUID case, citext case and
    // timestamptz offsets, for example) need to resolve to the row it found.
    let sql = format!(
        "SELECT json_build_array({}.{}, {}) FROM {} CROSS JOIN LATERAL ({}) AS t",
        postrust_sql::escape_ident(representation_alias),
        postrust_sql::escape_ident(ordinality_column),
        row_json("t", &lookup.row_column_types),
        representations_sql,
        projected_rows,
    );
    let mut tx = begin_with_session(pool, gql_ctx).await?;
    let rows = execute_query_on(&mut tx, &sql, &bound_values).await?;
    tx.commit().await?;

    let mut by_ordinal = std::iter::repeat_with(|| None)
        .take(representations.len())
        .collect::<Vec<_>>();
    for result in rows {
        let serde_json::Value::Array(mut pair) = result else {
            return Err(async_graphql::Error::new(
                "entity query returned an invalid result",
            ));
        };
        if pair.len() != 2 {
            return Err(async_graphql::Error::new(
                "entity query returned an invalid result",
            ));
        }
        let row = pair.pop().expect("the result pair has two values");
        let ordinality = pair
            .pop()
            .and_then(|value| value.as_u64())
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value < by_ordinal.len())
            .ok_or_else(|| async_graphql::Error::new("entity query returned an invalid ordinal"))?;
        by_ordinal[ordinality] = Some(row);
    }
    Ok(by_ordinal)
}

/// Validate an entity key and normalize explicit GraphQL `ID` overrides to
/// their integer, text or UUID storage type. `_Any` deliberately skips the
/// field-level checks ordinary GraphQL arguments receive.
fn normalized_entity_key_values(
    values: &serde_json::Map<String, serde_json::Value>,
    key_columns: &[EntityKeyColumn],
    type_name: &str,
) -> Result<Vec<serde_json::Value>, async_graphql::Error> {
    let mut key = Vec::with_capacity(key_columns.len());
    for key_column in key_columns {
        let value = values.get(&key_column.field_name).ok_or_else(|| {
            async_graphql::Error::new(format!(
                "entity representation for \"{}\" is missing key field \"{}\"",
                type_name, key_column.field_name
            ))
        })?;
        key.push(normalize_entity_key_value(type_name, key_column, value)?);
    }
    Ok(key)
}

fn normalize_entity_key_value(
    type_name: &str,
    key_column: &EntityKeyColumn,
    value: &serde_json::Value,
) -> Result<serde_json::Value, async_graphql::Error> {
    let invalid = |expected: &str| {
        async_graphql::Error::new(format!(
            "entity representation for \"{}\" has invalid key field \"{}\": expected {}, found {}",
            type_name,
            key_column.field_name,
            expected,
            json_value_kind(value)
        ))
    };

    if key_column.explicit_id {
        return normalize_graphql_id(value, &key_column.pg_type).ok_or_else(|| {
            invalid(&format!(
                "an ID compatible with PostgreSQL type \"{}\"",
                key_column.pg_type
            ))
        });
    }

    let pg_type = key_column.pg_type.trim().to_ascii_lowercase();
    let normalized = if matches!(pg_type.as_str(), "int8" | "bigint") {
        match value {
            serde_json::Value::Number(number) => number.as_i64(),
            serde_json::Value::String(text) => text.parse::<i64>().ok(),
            _ => None,
        }
        .map(serde_json::Value::from)
    } else if integer_bounds(&pg_type).is_some() {
        value.as_i64().and_then(|integer| {
            let (min, max) = integer_bounds(&pg_type)?;
            (min..=max)
                .contains(&integer)
                .then(|| serde_json::Value::from(integer))
        })
    } else if matches!(
        pg_type.as_str(),
        "float4" | "float8" | "real" | "double precision"
    ) {
        value
            .as_f64()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
    } else if matches!(pg_type.as_str(), "numeric" | "decimal") {
        match value {
            serde_json::Value::Number(number) => {
                Some(serde_json::Value::String(number.to_string()))
            }
            serde_json::Value::String(text) if text.parse::<sqlx::types::BigDecimal>().is_ok() => {
                Some(serde_json::Value::String(text.clone()))
            }
            _ => None,
        }
    } else if matches!(pg_type.as_str(), "bool" | "boolean") {
        value.as_bool().map(serde_json::Value::Bool)
    } else if matches!(pg_type.as_str(), "json" | "jsonb") {
        Some(value.clone())
    } else if is_array_type(&pg_type) {
        value.is_array().then(|| value.clone())
    } else {
        value
            .as_str()
            .map(|text| serde_json::Value::String(text.to_string()))
    };

    normalized.ok_or_else(|| {
        invalid(&format!(
            "a value compatible with PostgreSQL type \"{}\"",
            key_column.pg_type
        ))
    })
}

fn normalize_graphql_id(value: &serde_json::Value, pg_type: &str) -> Option<serde_json::Value> {
    if integer_bounds(pg_type).is_some() {
        let integer = match value {
            serde_json::Value::Number(number) => number.as_i64(),
            serde_json::Value::String(text) => text.parse::<i64>().ok(),
            _ => None,
        }?;
        let (min, max) = integer_bounds(pg_type)?;
        return (min..=max)
            .contains(&integer)
            .then(|| serde_json::Value::from(integer));
    }
    if pg_type.eq_ignore_ascii_case("uuid") {
        return normalize_uuid(value).map(serde_json::Value::String);
    }
    if is_text_type(pg_type) {
        return match value {
            serde_json::Value::String(s) => Some(serde_json::Value::String(s.clone())),
            serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => {
                Some(serde_json::Value::String(n.to_string()))
            }
            _ => None,
        };
    }
    None
}

fn integer_bounds(pg_type: &str) -> Option<(i64, i64)> {
    match pg_type.trim().to_ascii_lowercase().as_str() {
        "int2" | "smallint" => Some((i16::MIN.into(), i16::MAX.into())),
        "int4" | "int" | "integer" => Some((i32::MIN.into(), i32::MAX.into())),
        "int8" | "bigint" => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

fn is_text_type(pg_type: &str) -> bool {
    matches!(
        pg_type.trim().to_ascii_lowercase().as_str(),
        "text" | "varchar" | "character varying" | "char" | "character" | "bpchar" | "citext"
    )
}

fn normalize_uuid(value: &serde_json::Value) -> Option<String> {
    sqlx::types::Uuid::parse_str(value.as_str()?)
        .ok()
        .map(|uuid| uuid.to_string())
}

fn json_value_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// Add the root fields for functions that answer with rows of a table.
///
/// The same arguments a table's own root field takes, because the rows are the
/// same rows: what the function adds is `args`, which is where its own
/// arguments go so that a parameter called `limit` cannot shadow the one that
/// pages the result.
fn add_function_fields(
    mut root: Object,
    generated: &GeneratedSchema,
    volatile: bool,
    max_rows: Option<i64>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
) -> Object {
    // The names the root already carries, from the tables. A function may be
    // named after one -- `create function t() returns setof t` is an ordinary
    // way to write a parameterised view -- and `Object::field` *panics* on a
    // duplicate, so an unguarded collision is a server that will not start.
    let taken: HashSet<&str> = if volatile {
        generated
            .mutation_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect()
    } else {
        generated
            .query_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect()
    };

    for function in &generated.function_fields {
        if function.volatile != volatile {
            continue;
        }
        if taken.contains(function.name.as_str()) {
            tracing::warn!(
                "not exposing {}.{}({}) -- a table already has a root field \
                 called {}",
                function.schema_name,
                function.function_name,
                function.argument_signature(),
                function.name,
            );
            continue;
        }
        let spec = Arc::new(QueryFieldSpec {
            schema_name: function.returns_table.0.clone(),
            table_name: function.returns_table.1.clone(),
            type_name: function.returns.clone(),
            is_by_pk: false,
            pk_columns: Vec::new(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: Some(FunctionCall::of(function)),
        });

        let mut field = Field::new(
            &function.name,
            match function.one {
                true => TypeRef::named(&function.returns),
                false => TypeRef::named_nn_list_nn(&function.returns),
            },
            move |ctx| {
                let spec = Arc::clone(&spec);
                FieldFuture::new(async move { resolve_query(&ctx, &spec).await })
            },
        );
        if !function.arguments.is_empty() {
            field = field.argument(InputValue::new("args", function_args_type(function)));
        }
        field = field
            .argument(InputValue::new(
                "where",
                TypeRef::named(crate::input::bool_exp::bool_exp_type_name(
                    &function.local_returns,
                )),
            ))
            .argument(InputValue::new(
                "order_by",
                TypeRef::named_nn_list(crate::input::order_by::order_by_type_name(
                    &function.local_returns,
                )),
            ))
            .argument(InputValue::new(
                "distinct_on",
                TypeRef::named_nn_list(crate::input::order_by::select_column_type_name(
                    &function.local_returns,
                )),
            ))
            .argument(InputValue::new("limit", TypeRef::named("Int")))
            .argument(InputValue::new("offset", TypeRef::named("Int")));
        if let Some(description) = &function.description {
            field = field.description(description);
        }
        root = root.field(field);

        // Whether the rows may be counted is the returned table's permission
        // to say, and calling a function for them does not change it.
        if !function.aggregates {
            continue;
        }

        // The same rows, with numbers about them. Every table root has one and
        // so does every function root: `search_tracks_aggregate(args: {…})`
        // counts what `search_tracks(args: {…})` would have answered with,
        // which means calling the function and taking the same arguments.
        let agg_spec = Arc::new(AggregateSpec {
            schema_name: function.returns_table.0.clone(),
            table_name: function.returns_table.1.clone(),
            type_name: function.returns.clone(),
            max_rows,
            relationships: Arc::clone(&relationships),
            names: Arc::clone(&names),
            call: Some(FunctionCall::of(function)),
        });
        let mut aggregate = Field::new(
            format!("{}_aggregate", function.name),
            TypeRef::named_nn(crate::schema::aggregate::aggregate_type_name(
                &function.local_returns,
            )),
            move |ctx| {
                let agg_spec = Arc::clone(&agg_spec);
                FieldFuture::new(async move { resolve_aggregate(&ctx, &agg_spec).await })
            },
        );
        if !function.arguments.is_empty() {
            aggregate = aggregate.argument(InputValue::new("args", function_args_type(function)));
        }
        aggregate = with_row_arguments(aggregate, &function.local_returns).description(format!(
            "fetch aggregated fields from the table: \"{}\"",
            function.returns_table.1
        ));
        root = root.field(aggregate);
    }
    root
}

/// The type of a function field's `args`.
///
/// Required only where the function requires something. One whose every
/// parameter has a default can be called with none of them, and asking for
/// `args: {}` to say so refused the call Hasura answers.
fn function_args_type(function: &crate::schema::FunctionField) -> TypeRef {
    let name = format!("{}_args", function.name);
    match function.arguments.iter().any(|(_, _, required)| *required) {
        true => TypeRef::named_nn(name),
        false => TypeRef::named(name),
    }
}

/// The FROM entry for a root field that calls a function.
///
/// Aliased as the table the function answers with rows of, so a filter or an
/// ordering written against that table's columns finds them: without it the
/// FROM clause names the function and `article.score` is a table nobody
/// mentioned. Whatever the caller put under `args` is bound here, which is why
/// it takes the parameter list.
fn function_source(
    ctx: &ResolverContext<'_>,
    call: &FunctionCall,
    alias: &str,
    bound_values: &mut Vec<serde_json::Value>,
) -> Result<String, async_graphql::Error> {
    let given = ctx
        .args
        .try_get("args")
        .ok()
        .map(|v| accessor_to_json(&v))
        .unwrap_or_else(|| serde_json::json!({}));
    let mut passed = Vec::new();
    for (name, _, required) in &call.arguments {
        match given.get(name) {
            None if *required => {
                // Hasura's words and its code for it, which is not the one a
                // missing argument of anything else gets.
                return Err(at_path(
                    coded_error("not-supported", "Non default arguments cannot be omitted"),
                    &format!("$.selectionSet.{}.args.args", ctx.field().name()),
                ));
            }
            // An argument left out is left out, so the function's own default
            // applies. Passing null instead would override it.
            None => continue,
            Some(value) => {
                // Named notation, so the arguments a client did give land on
                // the parameters it meant regardless of order. A GraphQL Int
                // binds as a bigint, and `f(article_id => bigint)` is not
                // `f(integer)` -- the function is looked up by the types of
                // what it was handed, so what it was handed has to be the
                // types it declares.
                let (_, pg_type, _) = call
                    .arguments
                    .iter()
                    .find(|(argument, _, _)| argument == name)
                    .expect("iterating the arguments");
                passed.push(format!(
                    "{} => ${}::{}",
                    postrust_sql::escape_ident(name),
                    bound_values.len() + 1,
                    pg_type
                ));
                bound_values.push(value.clone());
            }
        }
    }
    // The session argument is not the client's to send: it says who is
    // asking, and a caller that could write it could name any identity it
    // liked. It is filled here, from the verified token.
    if let Some(session) = &call.session_argument {
        passed.push(format!(
            "{} => {}",
            postrust_sql::escape_ident(session),
            SESSION_ARGUMENT
        ));
    }
    Ok(format!(
        "{}.{}({}) AS {}",
        postrust_sql::escape_ident(&call.schema),
        postrust_sql::escape_ident(&call.name),
        passed.join(", "),
        postrust_sql::escape_ident(alias)
    ))
}

/// A function a root field calls instead of reading a table.
struct FunctionCall {
    schema: String,
    name: String,
    arguments: Vec<(String, String, bool)>,
    /// The parameter filled from the caller's session rather than from the
    /// request. See [`crate::schema::FunctionField::session_argument`].
    session_argument: Option<String>,
    /// Whether it answers with one row: see [`crate::schema::FunctionField::one`].
    one: bool,
}

impl FunctionCall {
    fn of(function: &crate::schema::FunctionField) -> Arc<Self> {
        Arc::new(Self {
            schema: function.schema_name.clone(),
            name: function.function_name.clone(),
            arguments: function.arguments.clone(),
            session_argument: function.session_argument.clone(),
            one: function.one,
        })
    }

    /// The condition that leaves out the row of nulls a function returning
    /// one row answers with where it has none to return. `SELECT * FROM f()`
    /// is always a row for such a function, and one of nothing but nulls is
    /// how PostgreSQL spells "no row" there.
    fn has_a_row(&self, source_ref: &str) -> Option<String> {
        self.one.then(|| format!("NOT ({} IS NULL)", source_ref))
    }
}

/// Everything an aggregate field's resolver needs.
struct AggregateSpec {
    schema_name: String,
    table_name: String,
    type_name: String,
    max_rows: Option<i64>,
    relationships: Arc<HashMap<String, Vec<RelationshipField>>>,
    names: Arc<crate::names::NameOverrides>,
    /// Set where the rows come from a function rather than from the table
    /// itself, exactly as it is on [`QueryFieldSpec`]. Counting the rows a
    /// function answers with means calling it.
    call: Option<Arc<FunctionCall>>,
}

/// Resolve an aggregate field.
///
/// One pass over the selection decides what SQL to write: a client asking only
/// for `count` should not pay for the rows, and one asking only for `nodes`
/// should not pay for a second scan. Both halves read from the same filtered
/// subquery, so `aggregate` describes exactly the set `nodes` came from.
async fn resolve_aggregate<'a>(
    ctx: &ResolverContext<'a>,
    spec: &AggregateSpec,
) -> Result<Option<FieldValue<'a>>, async_graphql::Error> {
    Ok(Some(FieldValue::value(aggregate_value(ctx, spec).await?)))
}

/// The numbers an aggregate field answers with.
///
/// Split from the resolver for the reason [`query_rows`] is: a subscription
/// reads them over and over and has to tell one answer from the last.
async fn aggregate_value(
    ctx: &ResolverContext<'_>,
    spec: &AggregateSpec,
) -> Result<Value, async_graphql::Error> {
    aggregate_values(ctx, spec, None)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| async_graphql::Error::new("an aggregate came to nothing"))
}

/// [`aggregate_value`], once for each key of `joined` and in their order:
/// the aggregate of the rows that key is joined to, by the lateral join
/// [`Joined`] describes. Without `joined`, the one answer.
async fn aggregate_values(
    ctx: &ResolverContext<'_>,
    spec: &AggregateSpec,
    joined: Option<Joined<'_>>,
) -> Result<Vec<Value>, async_graphql::Error> {
    use crate::schema::aggregate as agg;

    let pool = ctx.data::<PgPool>()?;
    let gql_ctx = ctx.data::<GraphQLContext>()?;

    let mut bound_values: Vec<serde_json::Value> = Vec::new();
    // A function's own arguments are bound before anything else, so a
    // predicate written beside them continues the numbering rather than
    // colliding with it.
    let source = match &spec.call {
        None => format!(
            "{}.{}",
            postrust_sql::escape_ident(&spec.schema_name),
            postrust_sql::escape_ident(&spec.table_name)
        ),
        Some(call) => function_source(ctx, call, &spec.table_name, &mut bound_values)?,
    };

    let mut where_sql = String::new();
    // The keys are the first parameter, as they are where rows are read: a
    // joined field is of a table, so no function's arguments come before.
    let join_sql = joined.as_ref().map(|joined| {
        bound_values.push(serde_json::Value::String(
            serde_json::Value::from(joined.keys.to_vec()).to_string(),
        ));
        let conditions: Vec<String> = joined
            .on
            .iter()
            .enumerate()
            .map(|(at, (column, castable))| {
                format!(
                    "{}.{} = ({}.v->>{})::{}",
                    source,
                    postrust_sql::escape_ident(column),
                    JOINED_KEY,
                    at,
                    castable
                )
            })
            .collect();
        conditions.join(" AND ")
    });
    {
        // Counting rows is reading them, so the permission applies here in the
        // same breath as the request's own filter -- otherwise `count` would
        // report a total the same role cannot list.
        // `where: null` on a read is a read with no `where`, as in Hasura.
        // Only at the top and only of a read: a null *inside* an expression
        // is refused, and a write's `where` may not be null at all.
        let requested = ctx
            .args
            .try_get("where")
            .ok()
            .map(|v| accessor_to_json(&v))
            .filter(|v| !v.is_null());
        let permission = permission_predicate(
            &gql_ctx.caller(),
            spec.names.as_ref(),
            &spec.schema_name,
            &spec.table_name,
        )?;
        if let Some(predicate) = and_predicates(requested, permission)? {
            let guard = gql_ctx
                .schema_cache
                .get()
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let cache = guard
                .as_ref()
                .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
            // A function's rows are read under the table's name as an alias,
            // not from the table itself -- the same split the row read makes.
            // Counting them under the qualified name answered `invalid
            // reference to FROM-clause entry for table "Track"` the moment a
            // permission referred to a column, which is any permission that
            // follows a relationship.
            let scope = match &spec.call {
                None => WhereScope::table(
                    &spec.schema_name,
                    &spec.table_name,
                    &spec.type_name,
                    spec.names.as_ref(),
                )
                .with_resolution(cache, spec.relationships.as_ref()),
                Some(_) => WhereScope::for_alias(
                    &spec.schema_name,
                    &spec.table_name,
                    &spec.table_name,
                    &spec.type_name,
                    cache,
                    spec.relationships.as_ref(),
                    spec.names.as_ref(),
                ),
            }
            .for_caller(gql_ctx.caller());
            let (sql, values) =
                build_where_clause(Some(&predicate), bound_values.len() + 1, &scope)?;
            if !sql.is_empty() {
                where_sql = format!(" {}", sql);
                bound_values.extend(values);
            }
        }
    }
    if let Some(has_a_row) = spec
        .call
        .as_ref()
        .and_then(|call| call.has_a_row(&postrust_sql::escape_ident(&spec.table_name)))
    {
        where_sql = match where_sql.is_empty() {
            true => format!(" WHERE {}", has_a_row),
            false => format!("{} AND {}", where_sql, has_a_row),
        };
    }
    // One more term of the conjunction: it can only narrow.
    if let Some(join_sql) = &join_sql {
        where_sql = match where_sql.is_empty() {
            true => format!(" WHERE {join_sql}"),
            false => format!(
                " WHERE {join_sql} AND ({})",
                where_sql.trim_start().trim_start_matches("WHERE ")
            ),
        };
    }
    // Each key's answer, as it comes.
    let keys = joined.as_ref().map_or(1, |joined| joined.keys.len());
    let mut results = vec![async_graphql::indexmap::IndexMap::new(); keys];
    let keyed = |sql: String, alias: &str| match join_sql {
        None => sql,
        Some(_) => format!(
            "SELECT json_build_object('k', {key}.at, 'r', {alias}.r) \
             FROM json_array_elements($1::json) WITH ORDINALITY AS {key}(v, at) \
             CROSS JOIN LATERAL ({sql}) {alias}",
            key = JOINED_KEY,
        ),
    };
    // Which key a row of a keyed statement is of, and the row.
    let apart =
        |row: serde_json::Value| -> Result<(usize, serde_json::Value), async_graphql::Error> {
            if join_sql.is_none() {
                return Ok((0, row));
            }
            let mut row = row;
            let at = row
                .get("k")
                .and_then(serde_json::Value::as_u64)
                .and_then(|at| usize::try_from(at).ok())
                .and_then(|at| at.checked_sub(1))
                .filter(|at| *at < keys)
                .ok_or_else(|| async_graphql::Error::new("a joined row has no key"))?;
            Ok((
                at,
                row.get_mut("r")
                    .map(serde_json::Value::take)
                    .unwrap_or_default(),
            ))
        };
    // Below a mutation that has written, in its transaction; see
    // `query_rows_joined`.
    let mut shared = match joined.is_some() {
        true => Some(gql_ctx.write.lock().await).filter(|write| write.is_some()),
        false => None,
    };

    let order_sql = build_order_by_clause(
        ctx,
        &gql_ctx.schema_cache,
        &spec.schema_name,
        &spec.table_name,
        &spec.type_name,
        spec.relationships.as_ref(),
        // A function's rows are read under the table's name as an alias, as
        // the predicate above knows; ordered by the table's qualified name
        // they were an "invalid reference to FROM-clause entry".
        &match &spec.call {
            None => format!(
                "{}.{}",
                postrust_sql::escape_ident(&spec.schema_name),
                postrust_sql::escape_ident(&spec.table_name)
            ),
            Some(_) => postrust_sql::escape_ident(&spec.table_name),
        },
        spec.names.as_ref(),
        gql_ctx.caller(),
        &mut bound_values,
    )
    .await?;

    let requested_limit = ctx.args.try_get("limit").ok().and_then(|v| v.i64().ok());
    let offset = ctx.args.try_get("offset").ok().and_then(|v| v.i64().ok());
    let ceiling = match (
        spec.max_rows,
        permission_limit(
            &gql_ctx.caller(),
            spec.names.as_ref(),
            &spec.schema_name,
            &spec.table_name,
        ),
    ) {
        (Some(configured), Some(granted)) => Some(configured.min(granted)),
        (only, None) | (None, only) => only,
    };
    let limit = match (requested_limit, ceiling) {
        (Some(requested), Some(ceiling)) => Some(requested.min(ceiling)),
        (Some(requested), None) => Some(requested),
        (None, ceiling) => ceiling,
    };

    let columns = match &spec.call {
        None => spec
            .names
            .row_columns(&spec.schema_name, &spec.table_name, None),
        // A function's rows are its answer, not a table read by this role.
        Some(_) => "*".to_string(),
    };
    // `distinct_on` is an argument of this field as of the rows': it was
    // offered and not read, so `project_aggregate(distinct_on: status)`
    // counted every project where it was asked how many statuses there are.
    let distinct_on = build_distinct_on(
        ctx,
        &gql_ctx.schema_cache,
        &spec.schema_name,
        &spec.table_name,
        spec.names.as_ref(),
    )
    .await?;
    let (distinct_sql, order_sql) = {
        let (prefix, order) =
            distinct_on_clause(&distinct_on, order_sql.strip_prefix(" ORDER BY "))?;
        (
            prefix,
            match order {
                Some(order) => format!(" ORDER BY {}", order),
                None => String::new(),
            },
        )
    };
    let rows = format!(
        "SELECT {}{} FROM {}{}{}",
        distinct_sql, columns, source, where_sql, order_sql
    );

    // What `nodes` reads: the page, bounded by whichever ceiling is lowest.
    let mut inner = rows.clone();
    if let Some(limit) = limit {
        inner.push_str(&format!(" LIMIT {}", limit));
    }
    if let Some(offset) = offset {
        inner.push_str(&format!(" OFFSET {}", offset));
    }

    // What `aggregate` reads, which is not the same rows. A count is not a
    // page: a ceiling exists to bound how many rows travel, and answering
    // "how many are there" with "as many as I would have sent you" is not an
    // answer to the question. Hasura says so too -- a role limited to one row
    // of `article` still counts three of them and still gets `max(id)` over
    // all three, which is what `agg_perm` tests.
    //
    // The request's own `limit` and `offset` do still apply: those were asked
    // for, and `article_aggregate(limit: 2)` is a question about two rows. The
    // corpus proves this only for the permission's ceiling; the configured one
    // is treated the same way because the reason is the same, and because a
    // server whose `PGRST_MAX_ROWS` silently became the answer to `count`
    // would be wrong in the way that is hardest to notice.
    let mut counted = rows;
    if let Some(limit) = requested_limit {
        counted.push_str(&format!(" LIMIT {}", limit));
    }
    if let Some(offset) = offset {
        counted.push_str(&format!(" OFFSET {}", offset));
    }

    // What the client actually asked for. Two selections of one aggregate are
    // one entry: `sum { id }` beside `totals: sum { views }` reads the same
    // object under two names, so the columns are the union of what both named
    // and the object is built once.
    let mut wants_nodes = false;
    let mut wants_aggregate = false;
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // `count` is different: each occurrence may count something else, so each
    // is answered under the name it was asked for.
    let mut counts: Vec<(String, String)> = Vec::new();
    for selection in ctx.field().selection_set() {
        match selection.name() {
            "nodes" => wants_nodes = true,
            "aggregate" => {
                wants_aggregate = true;
                for function in selection.selection_set() {
                    // Answered by the schema, at this level and the one below.
                    if function.name() == "__typename" {
                        continue;
                    }
                    if function.name() == "count" {
                        counts.push((
                            function.alias().unwrap_or("count").to_string(),
                            count_expression(
                                function,
                                (&spec.schema_name, &spec.table_name),
                                None,
                                spec.names.as_ref(),
                            ),
                        ));
                        continue;
                    }
                    // Entered even when it names no column: `max { __typename }`
                    // is an object with nothing in it, not a null.
                    let columns = wanted.entry(function.name().to_string()).or_default();
                    for column in function.selection_set() {
                        let name = column.name().to_string();
                        if name != "__typename" && !columns.contains(&name) {
                            columns.push(name);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Whatever `aggregate` names -- even if that is only `__typename` -- it is
    // an object, so it is answered rather than left null.
    if wants_aggregate {
        // `count` is answered whether or not it was asked for: the aggregate
        // type's own resolver reads a missing key as zero, and a client that
        // asked for nothing else still gets a number rather than a null.
        let mut parts = match counts.iter().any(|(key, _)| key == "count") {
            true => Vec::new(),
            false => vec!["'count', count(*)".to_string()],
        };
        for (key, expression) in &counts {
            parts.push(format!(
                "{}, {}",
                postrust_sql::quote_literal(key),
                expression
            ));
        }
        for (function, columns) in &wanted {
            // The function name comes from the schema, not from the request:
            // a selection can only name a field that was generated, so there
            // is no path from client text to this identifier.
            let sql_function = agg::NUMERIC_AGGREGATES
                .iter()
                .chain(agg::ORDERED_AGGREGATES.iter())
                .find(|(name, _)| name == function)
                .map(|(name, _)| *name)
                .ok_or_else(|| {
                    async_graphql::Error::new(format!("unknown aggregate \"{}\"", function))
                })?;
            let per_column: Vec<String> = columns
                .iter()
                .map(|field| {
                    let source = spec
                        .names
                        .column_source(&spec.schema_name, &spec.table_name, field)
                        .unwrap_or(field);
                    format!(
                        "{}, {}({})",
                        postrust_sql::quote_literal(field),
                        sql_function,
                        postrust_sql::escape_ident(source)
                    )
                })
                .collect();
            parts.push(format!(
                "'{}', json_build_object({})",
                sql_function,
                per_column.join(", ")
            ));
        }

        let sql = keyed(
            format!(
                "SELECT json_build_object({}) AS r FROM ({}) AS pgrst_agg",
                parts.join(", "),
                counted
            ),
            "pgrst_each",
        );
        let rows = match shared.as_deref_mut() {
            Some(Some(write)) => execute_query_on(write, &sql, &bound_values).await?,
            _ => {
                let mut conn = begin_with_session(pool, gql_ctx).await?;
                let rows = execute_query_on(&mut conn, &sql, &bound_values).await?;
                conn.commit().await?;
                rows
            }
        };
        for row in rows {
            let (at, row) = apart(row)?;
            if let (Some(result), Value::Object(map)) = (results.get_mut(at), json_to_value(row)) {
                result.insert(async_graphql::Name::new("aggregate"), Value::Object(map));
            }
        }
    }

    if wants_nodes {
        // `nodes` is the same rows selection the plain root field answers, so
        // it gets the same projection: computed fields, which are functions of
        // the row rather than part of it, and relationships, which are
        // correlated subselects. Reading it as columns alone was why a
        // relationship asked for beside a count came back null.
        let nodes = ctx
            .field()
            .selection_set()
            .find(|selection| selection.name() == "nodes")
            .ok_or_else(|| async_graphql::Error::new("nodes was asked for and then was not"))?;

        // The aggregate query has already been sent, so its parameters are
        // fixed; anything an embed binds continues that numbering in a vector
        // of its own.
        let mut node_values = bound_values.clone();
        let (projection, row_column_types) = {
            let guard = gql_ctx
                .schema_cache
                .get()
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let cache = guard
                .as_ref()
                .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
            let qi = postrust_core::api_request::QualifiedIdentifier::new(
                &spec.schema_name,
                &spec.table_name,
            );
            let table = cache.get_table(&qi);
            let mut param_idx = node_values.len() + 1;
            let computed = match table {
                Some(table) => computed_projections(
                    table,
                    nodes.selection_set(),
                    "src",
                    spec.names.as_ref(),
                    cache,
                    &mut param_idx,
                    &mut node_values,
                )?,
                None => Vec::new(),
            };
            let embeds = build_embed_expressions(
                &gql_ctx.caller(),
                cache,
                spec.relationships.as_ref(),
                &spec.type_name,
                "src",
                nodes.selection_set(),
                spec.max_rows,
                &mut 0,
                &mut param_idx,
                &mut node_values,
                spec.names.as_ref(),
            )?;
            // A renamed column is renamed here, in the projection over the
            // subquery -- not inside it, where `src` has to stay the table's
            // own composite for a computed field to be passed the row.
            let mut projection = table
                .and_then(|table| rename_projection(table, "src", spec.names.as_ref()))
                .unwrap_or_else(|| "src.*".to_string());
            for expression in &computed {
                projection.push_str(", ");
                projection.push_str(expression);
            }
            for (field_name, expression) in &embeds {
                projection.push_str(", ");
                projection.push_str(expression);
                projection.push_str(" AS ");
                projection.push_str(&postrust_sql::escape_ident(field_name));
            }
            (
                projection,
                table
                    .map(|table| exposed_column_types(table, spec.names.as_ref()))
                    .unwrap_or_default(),
            )
        };

        let sql = keyed(
            format!(
                "SELECT {} AS r FROM (SELECT {} FROM ({}) AS src) AS pgrst_nodes",
                row_json("pgrst_nodes", &row_column_types),
                projection,
                inner
            ),
            "pgrst_each",
        );
        let rows = match shared.as_deref_mut() {
            Some(Some(write)) => execute_query_on(write, &sql, &node_values).await?,
            _ => {
                let mut conn = begin_with_session(pool, gql_ctx).await?;
                let rows = execute_query_on(&mut conn, &sql, &node_values).await?;
                conn.commit().await?;
                rows
            }
        };
        let mut nodes = vec![Vec::new(); keys];
        for row in rows {
            let (at, row) = apart(row)?;
            if let Some(nodes) = nodes.get_mut(at) {
                nodes.push(json_to_value(row));
            }
        }
        for (result, nodes) in results.iter_mut().zip(nodes) {
            result.insert(async_graphql::Name::new("nodes"), Value::List(nodes));
        }
    }

    let _ = &spec.type_name;
    Ok(results.into_iter().map(Value::Object).collect())
}

/// Resolve a query field.
async fn resolve_query<'a>(
    ctx: &ResolverContext<'a>,
    spec: &QueryFieldSpec,
) -> Result<Option<FieldValue<'a>>, async_graphql::Error> {
    Ok(rows_as_field_value(
        query_rows(ctx, spec).await?,
        spec.one_row(),
    ))
}

/// The rows a query field answers with, as JSON.
///
/// Split from the field's own resolver because a subscription reads the same
/// rows over and over and has to tell one answer from the last: a
/// `FieldValue` is neither comparable nor readable, and this is.
async fn query_rows(
    ctx: &ResolverContext<'_>,
    spec: &QueryFieldSpec,
) -> Result<Vec<serde_json::Value>, async_graphql::Error> {
    Ok(query_rows_joined(ctx, spec, None, None).await?.0)
}

/// Where a `_stream` subscription has read to, and how it reads on.
///
/// A stream is not a live query: it answers with the rows past a cursor, a
/// batch at a time, and each batch moves the cursor to its last row. What has
/// been sent is never sent again, and a row changed behind the cursor is not
/// news.
#[derive(Clone)]
struct StreamCursor {
    /// The column, as the schema names it and as the table does.
    field: String,
    column: String,
    descending: bool,
    /// The value the next batch comes after.
    after: serde_json::Value,
    batch: i64,
}

impl StreamCursor {
    /// Read from a stream field's arguments.
    fn from_arguments(
        ctx: &ResolverContext<'_>,
        spec: &QueryFieldSpec,
        columns: &[(String, String)],
    ) -> Result<Self, async_graphql::Error> {
        let batch = ctx
            .args
            .try_get("batch_size")
            .ok()
            .and_then(|v| v.i64().ok())
            .filter(|batch| *batch > 0)
            .ok_or_else(|| validation_error("batch_size takes a number above zero"))?;
        let cursor = ctx
            .args
            .try_get("cursor")
            .ok()
            .map(|v| accessor_to_json(&v))
            .unwrap_or_default();
        // A list, of which one object is one item; and nulls in it are none.
        let cursors: Vec<&serde_json::Value> = match &cursor {
            serde_json::Value::Array(items) => items.iter().filter(|c| !c.is_null()).collect(),
            serde_json::Value::Null => Vec::new(),
            one => vec![one],
        };
        let [cursor] = cursors.as_slice() else {
            return Err(validation_error(match cursors.len() {
                0 => "a stream needs a cursor to start from",
                _ => "multiple column cursors are not supported yet",
            }));
        };
        let initial: Vec<(&String, &serde_json::Value)> = cursor
            .get("initial_value")
            .and_then(serde_json::Value::as_object)
            .map(|initial| initial.iter().filter(|(_, v)| !v.is_null()).collect())
            .unwrap_or_default();
        let [(field, after)] = initial.as_slice() else {
            return Err(validation_error(match initial.len() {
                0 => "a cursor's initial_value names the column to start from, and its value",
                _ => "multiple column cursors are not supported yet",
            }));
        };
        let column = columns
            .iter()
            .find(|(exposed, _)| exposed == *field)
            .map(|(_, column)| column.clone())
            .ok_or_else(|| {
                validation_error(format!(
                    "\"{}\" is not a column of \"{}\" a cursor can be on",
                    field, spec.table_name
                ))
            })?;
        Ok(Self {
            field: (*field).clone(),
            column,
            descending: cursor.get("ordering").and_then(serde_json::Value::as_str) == Some("DESC"),
            after: (*after).clone(),
            batch,
        })
    }

    /// The condition that is "past the cursor", as a client would write it.
    fn past(&self) -> serde_json::Value {
        let comparison = if self.descending { "_lt" } else { "_gt" };
        serde_json::json!({ self.field.as_str(): { comparison: self.after } })
    }
}

/// How many keys one statement reads the rows of.
const JOINED_AT_ONCE: usize = 1000;

/// What the keys of a join are called in its statement.
const JOINED_KEY: &str = "pgrst_key";

/// A condition a field puts on the rows it reads, beside what the request
/// asked for and what the role is allowed: the join of an extension's
/// [`rows_field`](crate::extension::SchemaExtender::rows_field).
///
/// The rows of many keys are read in one statement: the query a list field
/// makes, run once for each key by a lateral join, with the key's columns
/// equal to it as one more condition. So what the request asked for -- its
/// `where`, its order, its `limit` -- and what the role is allowed hold for
/// each key as they would alone, and it is PostgreSQL that says which rows
/// are whose: a value is compared as the column's type compares.
struct Joined<'j> {
    /// The columns, each with a type its value can be cast to.
    on: &'j [(String, String)],
    /// A value for each column, for every object. None is null, a list or
    /// an object.
    keys: &'j [Vec<serde_json::Value>],
    /// Whether at most one row is wanted for each.
    one: bool,
}

/// [`query_rows`], with `joined` narrowing what is read. It can only narrow:
/// it is one more term of the conjunction the permission is a term of.
///
/// With `joined`, the second of the pair is the rows of each key, in the
/// keys' order, and the first is empty.
async fn query_rows_joined(
    ctx: &ResolverContext<'_>,
    spec: &QueryFieldSpec,
    joined: Option<Joined<'_>>,
    stream: Option<&StreamCursor>,
) -> Result<(Vec<serde_json::Value>, Vec<Vec<serde_json::Value>>), async_graphql::Error> {
    let schema_name = spec.schema_name.as_str();
    let table_name = spec.table_name.as_str();
    let type_name = spec.type_name.as_str();
    let is_by_pk = spec.is_by_pk;
    let pk_columns = spec.pk_columns.as_slice();
    let relationships = spec.relationships.as_ref();

    let pool = ctx.data::<PgPool>()?;
    let gql_ctx = ctx.data::<GraphQLContext>()?;
    let is_joined = joined.is_some();

    debug!("Resolving query for table: {}", table_name);

    // Extract pagination arguments
    // A stream's batch is its limit: what is asked for, under the same
    // ceilings.
    let requested_limit: Option<i64> = match stream {
        Some(stream) => Some(stream.batch),
        None => ctx.args.try_get("limit").ok().and_then(|v| v.i64().ok()),
    };

    let offset: Option<i64> = ctx.args.try_get("offset").ok().and_then(|v| v.i64().ok());

    // A query that names no limit would otherwise select the whole table, so
    // the configured ceiling is applied as the limit in that case, and as an
    // upper bound when the query asks for more than it. A by-PK query resolves
    // to at most one row.
    let limit: Option<i64> = if is_by_pk || joined.as_ref().is_some_and(|joined| joined.one) {
        Some(1)
    } else {
        match (requested_limit, spec.row_ceiling(gql_ctx)) {
            (Some(requested), Some(ceiling)) => Some(requested.min(ceiling)),
            (Some(requested), None) => Some(requested),
            (None, ceiling) => ceiling,
        }
    };

    // Build the WHERE clause.
    //
    // A by-PK query filters on the table's key columns; each value is bound as
    // a parameter and cast to the column's type, since GraphQL scalars and
    // PostgreSQL types do not line up (a `uuid` key arrives as a String). A
    // list query filters on the `filter` argument, which takes the same shape
    // as a mutation's `where`.
    let mut where_sql = String::new();
    let mut bound_values: Vec<serde_json::Value> = Vec::new();

    // Where the rows come from. A function's own arguments are bound before
    // anything else, because they sit in the FROM clause and every other
    // parameter is numbered after them.
    let source = match &spec.call {
        // Aliased rather than named. A whole-row reference -- what a computed
        // field is passed -- can only be written as a bare name, and
        // `"public"."author"` is not one: PostgreSQL reads it as a column of a
        // table called `public`. An alias no column can share is a name that
        // works in both positions.
        None => format!(
            "{}.{} AS {}",
            postrust_sql::escape_ident(schema_name),
            postrust_sql::escape_ident(table_name),
            postrust_sql::escape_ident(READ_ROW)
        ),
        Some(call) => function_source(ctx, call, table_name, &mut bound_values)?,
    };

    // How a column of the source is referred to: a table by its qualified
    // name, a function's rows by the alias above.
    let source_ref = match &spec.call {
        None => postrust_sql::escape_ident(READ_ROW),
        Some(_) => postrust_sql::escape_ident(table_name),
    };

    if let Some(joined) = &joined {
        // The keys as one parameter, of JSON: `->>` gives each value as text,
        // whatever it was written as, and the cast makes of it what the
        // column is.
        bound_values.push(serde_json::Value::String(
            serde_json::Value::from(joined.keys.to_vec()).to_string(),
        ));
        let conditions: Vec<String> = joined
            .on
            .iter()
            .enumerate()
            .map(|(at, (column, castable))| {
                format!(
                    "{}.{} = ({}.v->>{})::{}",
                    source_ref,
                    postrust_sql::escape_ident(column),
                    JOINED_KEY,
                    at,
                    castable
                )
            })
            .collect();
        where_sql = format!(" WHERE {}", conditions.join(" AND "));
    }

    if is_by_pk {
        if pk_columns.is_empty() {
            return Err(async_graphql::Error::new(format!(
                "\"{}\" has no primary key, so it cannot be queried by key",
                table_name
            )));
        }

        let mut conditions = Vec::with_capacity(pk_columns.len());
        for (idx, (col_name, pg_type)) in pk_columns.iter().enumerate() {
            let field = spec
                .names
                .column(schema_name, table_name, col_name)
                .unwrap_or(col_name);
            let value = ctx.args.try_get(field).map_err(|_| {
                async_graphql::Error::new(format!(
                    "missing required primary key argument \"{}\"",
                    field
                ))
            })?;

            conditions.push(format!(
                "{} = ${}::{}",
                postrust_sql::escape_ident(col_name),
                idx + 1,
                pg_type
            ));
            bound_values.push(accessor_to_json(&value));
        }
        where_sql = format!(" WHERE {}", conditions.join(" AND "));
    }

    // What this role may read, beside what the request asked for. Applied to
    // both shapes and to neither: a query naming no `where` at all is still a
    // read, and a by-key query that skipped the permission would be the one
    // way to fetch a row the filter withholds.
    {
        let requested = match is_by_pk {
            true => None,
            // `where: null` is no `where`: see the aggregate's reading of it.
            false => ctx
                .args
                .try_get("where")
                .ok()
                .map(|v| accessor_to_json(&v))
                .filter(|v| !v.is_null()),
        };
        // Past the cursor, and whatever else was asked.
        let requested = match (stream, requested) {
            (None, requested) => requested,
            (Some(stream), None) => Some(stream.past()),
            (Some(stream), Some(requested)) => {
                Some(serde_json::json!({"_and": [requested, stream.past()]}))
            }
        };
        let permission = permission_predicate(
            &gql_ctx.caller(),
            spec.names.as_ref(),
            schema_name,
            table_name,
        )?;

        if let Some(predicate) = and_predicates(requested, permission)? {
            let guard = gql_ctx
                .schema_cache
                .get()
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let cache = guard
                .as_ref()
                .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
            let scope = match &spec.call {
                None => WhereScope::table(schema_name, table_name, type_name, spec.names.as_ref())
                    .under_alias(READ_ROW)
                    .with_resolution(cache, relationships)
                    .for_caller(gql_ctx.caller()),
                // A function's rows are the table's rows, so they are renamed
                // the same way; only how they are reached differs.
                Some(_) => WhereScope::for_alias(
                    schema_name,
                    table_name,
                    table_name,
                    type_name,
                    cache,
                    relationships,
                    spec.names.as_ref(),
                )
                .for_caller(gql_ctx.caller()),
            };
            let (filter_sql, filter_values) =
                build_where_clause(Some(&predicate), bound_values.len() + 1, &scope)?;
            if !filter_sql.is_empty() {
                // A by-key query already has a `WHERE`, so this joins it
                // rather than replacing it.
                where_sql = match where_sql.is_empty() {
                    true => format!(" {}", filter_sql),
                    false => format!(
                        "{} AND ({})",
                        where_sql,
                        filter_sql.trim_start_matches("WHERE ")
                    ),
                };
                bound_values.extend(filter_values);
            }
        }
    }

    if let Some(has_a_row) = spec
        .call
        .as_ref()
        .and_then(|call| call.has_a_row(&source_ref))
    {
        where_sql = match where_sql.is_empty() {
            true => format!(" WHERE {}", has_a_row),
            false => format!("{} AND {}", where_sql, has_a_row),
        };
    }

    // A by-key query resolves to one row, so neither ordering nor distinct
    // has anything to do.
    let (order_sql, distinct_on) = if is_by_pk {
        (String::new(), Vec::new())
    } else if let Some(stream) = stream {
        // In the cursor's order and no other: the last row of a batch is
        // where the next one starts.
        (
            format!(
                " ORDER BY {}.{} {}",
                source_ref,
                postrust_sql::escape_ident(&stream.column),
                if stream.descending { "DESC" } else { "ASC" }
            ),
            Vec::new(),
        )
    } else {
        (
            build_order_by_clause(
                ctx,
                &gql_ctx.schema_cache,
                schema_name,
                table_name,
                type_name,
                relationships,
                &source_ref,
                spec.names.as_ref(),
                gql_ctx.caller(),
                &mut bound_values,
            )
            .await?,
            build_distinct_on(
                ctx,
                &gql_ctx.schema_cache,
                schema_name,
                table_name,
                spec.names.as_ref(),
            )
            .await?,
        )
    };

    // PostgreSQL keeps the first row of each DISTINCT ON group in the query's
    // own order, and picks arbitrarily where the ordering does not begin with
    // the distinct columns -- so which row survives would depend on the plan.
    // Hasura refuses that query rather than answering it, and so does this:
    // prepending the distinct columns instead produced an answer, and a wrong
    // one, since `ORDER BY "department", "department" DESC` is decided by its
    // first term and sorts ascending.
    let (distinct_sql, order_sql) = {
        let written = order_sql.strip_prefix(" ORDER BY ");
        // Reported against the field's arguments as a whole: the rule is about
        // two of them disagreeing, so neither one is where it went wrong.
        let (prefix, order) = distinct_on_clause(&distinct_on, written).map_err(|error| {
            at_path(
                error,
                &format!(
                    "$.selectionSet.{}.args",
                    ctx.ctx.field().alias().unwrap_or(ctx.ctx.field().name())
                ),
            )
        })?;
        (
            prefix,
            match order {
                Some(order) => format!(" ORDER BY {}", order),
                None => String::new(),
            },
        )
    };

    // A computed column is a function of the row rather than part of it, so
    // it is not in `*` and is named only when it was asked for.
    let (computed, row_column_types) = {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        match guard.as_ref() {
            Some(cache) => {
                let qi =
                    postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
                match cache.get_table(&qi) {
                    Some(table) => {
                        let mut param_idx = bound_values.len() + 1;
                        (
                            computed_projections(
                                table,
                                ctx.field().selection_set(),
                                "src",
                                spec.names.as_ref(),
                                cache,
                                &mut param_idx,
                                &mut bound_values,
                            )?,
                            exposed_column_types(table, spec.names.as_ref()),
                        )
                    }
                    None => (Vec::new(), HashMap::new()),
                }
            }
            None => (Vec::new(), HashMap::new()),
        }
    };
    // ORDER BY, LIMIT and OFFSET belong inside the subquery: applying them to
    // the outer `row_to_json` projection would leave the ordering of the rows
    // that survive the limit unspecified.
    let columns = match &spec.call {
        None => spec.names.row_columns(schema_name, table_name, None),
        // A function's rows are its answer, not a table read by this role.
        Some(_) => "*".to_string(),
    };
    let mut inner = format!(
        "SELECT {}{} FROM {}{}{}",
        distinct_sql, columns, source, where_sql, order_sql
    );

    if let Some(limit) = limit {
        inner.push_str(&format!(" LIMIT {}", limit));
    }

    if let Some(offset) = offset {
        inner.push_str(&format!(" OFFSET {}", offset));
    }

    // Embed the requested relationships in this same query, as correlated
    // subselects in the SELECT list, so the whole selection is one round trip.
    let embed_expressions = {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        match guard.as_ref() {
            Some(cache) => {
                // Parameters bound inside an embed continue the outer query's
                // numbering: sqlx binds by position, so the values only have
                // to be pushed in the order their placeholders were handed
                // out.
                let mut param_idx = bound_values.len() + 1;
                build_embed_expressions(
                    &gql_ctx.caller(),
                    cache,
                    relationships,
                    type_name,
                    "src",
                    ctx.field().selection_set(),
                    spec.max_rows,
                    &mut 0,
                    &mut param_idx,
                    &mut bound_values,
                    spec.names.as_ref(),
                )?
            }
            None => Vec::new(),
        }
    };

    // A computed column is a function of the row, and the row it is a function
    // of is the table's -- not the subquery's. Projecting it inside the
    // subquery gave `src` an extra column, which is what made a computed
    // relationship beside it fail with `cannot cast type record to author`: a
    // subquery alias is only passable as a composite value while its columns
    // are exactly the table's. So both live out here, where `src` still is
    // one.
    let renamed = {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        guard
            .as_ref()
            .and_then(|cache| {
                cache.get_table(&postrust_core::api_request::QualifiedIdentifier::new(
                    schema_name,
                    table_name,
                ))
            })
            .and_then(|table| rename_projection(table, "src", spec.names.as_ref()))
    };
    let inner = if embed_expressions.is_empty() && computed.is_empty() && renamed.is_none() {
        inner
    } else {
        let mut projection = renamed.unwrap_or_else(|| "src.*".to_string());
        for expression in &computed {
            projection.push_str(", ");
            projection.push_str(expression);
        }
        for (field_name, expression) in &embed_expressions {
            projection.push_str(", ");
            projection.push_str(expression);
            projection.push_str(" AS ");
            projection.push_str(&postrust_sql::escape_ident(field_name));
        }
        format!("SELECT {} FROM ({}) AS src", projection, inner)
    };

    let sql = match is_joined {
        false => format!(
            "SELECT {} FROM ({}) t",
            row_json("t", &row_column_types),
            inner
        ),
        // Each row with the place of its key. The keys are the first
        // parameter that was bound. Not sorted by key: a sort need not keep
        // the order the rows of one key were asked for in, and they are put
        // with their key by its place, wherever they come.
        true => format!(
            "SELECT json_build_object('k', {key}.at, 'r', pgrst_rows.r) \
             FROM json_array_elements($1::json) WITH ORDINALITY AS {key}(v, at) \
             CROSS JOIN LATERAL (SELECT {} AS r FROM ({}) t) pgrst_rows",
            row_json("t", &row_column_types),
            inner,
            key = JOINED_KEY,
        ),
    };

    // One transaction for the query and any embeds hanging off it, so the role
    // applies to all of them and the parent and child rows come from a single
    // snapshot.
    //
    // A joined field under a mutation reads in the mutation's transaction
    // instead: what it is joined to may be what was just written, and a
    // second connection taken while the first is held is one a small pool
    // may not have. Only a joined field can be below a mutation's answer and
    // still come here, and it does so after the write let go of the lock.
    let mut shared = match is_joined {
        true => Some(gql_ctx.write.lock().await).filter(|write| write.is_some()),
        false => None,
    };
    let mut own = match shared {
        Some(_) => None,
        None => Some(begin_with_session(pool, gql_ctx).await?),
    };
    let tx: &mut sqlx::PgConnection = match (shared.as_deref_mut(), own.as_mut()) {
        (Some(Some(write)), _) => write,
        (_, Some(own)) => own,
        _ => return Err(async_graphql::Error::new("no transaction to read in")),
    };

    // Execute query - returns Vec<serde_json::Value>
    let mut result = execute_query_on(tx, &sql, &bound_values).await?;
    // Apart again, for what is done to the rows below.
    let mut whose = Vec::new();
    if is_joined {
        for row in &mut result {
            whose.push(row.get("k").and_then(serde_json::Value::as_u64));
            *row = row
                .get_mut("r")
                .map(serde_json::Value::take)
                .unwrap_or_default();
        }
    }

    // Anything the single-query form did not cover.
    if embed_expressions.is_empty() {
        let guard = gql_ctx
            .schema_cache
            .get()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let cache = guard
            .as_ref()
            .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;

        let embed_ctx = EmbedContext {
            schema_cache: cache,
            relationships,
            max_rows: spec.max_rows,
            names: spec.names.as_ref(),
        };

        embed_relationships(tx, &embed_ctx, type_name, ctx.field(), &mut result).await?;
    }

    // The mutation's is settled by whoever answers the request.
    if let Some(own) = own {
        own.commit().await?;
    }

    let Some(joined) = joined else {
        return Ok((result, Vec::new()));
    };
    let mut of_each = vec![Vec::new(); joined.keys.len()];
    for (row, at) in result.into_iter().zip(whose) {
        // Counted from one, as `WITH ORDINALITY` counts.
        let place = at
            .and_then(|at| usize::try_from(at).ok())
            .and_then(|at| at.checked_sub(1))
            .and_then(|at| of_each.get_mut(at));
        match place {
            Some(rows) => rows.push(row),
            None => return Err(async_graphql::Error::new("a joined row has no key")),
        }
    }
    Ok((Vec::new(), of_each))
}

/// The rows a field answers with, in the shape its type says.
///
/// A by-key field is one row or none; every other is a list, empty where
/// nothing matched rather than null.
fn rows_as_field_value<'a>(rows: Vec<serde_json::Value>, is_by_pk: bool) -> Option<FieldValue<'a>> {
    match is_by_pk {
        true => rows
            .into_iter()
            .next()
            .map(|v| FieldValue::value(json_to_value(v))),
        false => Some(FieldValue::list(
            rows.into_iter()
                .map(|v| FieldValue::value(json_to_value(v))),
        )),
    }
}

/// Resolve a mutation field.
#[allow(clippy::too_many_arguments)]
async fn resolve_mutation<'a>(
    ctx: &ResolverContext<'a>,
    schema_name: &str,
    table_name: &str,
    mutation_type: MutationType,
    pk_columns: &[(String, String)],
    relationships: &Arc<HashMap<String, Vec<RelationshipField>>>,
    type_names: &Arc<HashMap<(String, String), String>>,
    names: &Arc<crate::names::NameOverrides>,
    max_rows: Option<i64>,
) -> Result<Option<FieldValue<'a>>, async_graphql::Error> {
    let pool = ctx.data::<PgPool>()?;
    let gql_ctx = ctx.data::<GraphQLContext>()?;

    debug!(
        "Resolving mutation for table: {} type: {:?}",
        table_name, mutation_type
    );

    // A relationship or a computed field asked for beside the written columns
    // is not in `RETURNING`, so the rows are read again through the projection
    // an ordinary query uses -- and only when the selection asks for something
    // that needs it. A delete cannot do that afterwards and builds it into the
    // statement instead, which is why this is settled before the statement is.
    let type_name = type_names
        .get(&(schema_name.to_string(), table_name.to_string()))
        .cloned()
        .unwrap_or_else(|| table_name.to_string());

    let by_key = matches!(
        mutation_type,
        MutationType::InsertOne | MutationType::UpdateByPk | MutationType::DeleteByPk
    );
    let returning = if by_key {
        Some(ctx.field())
    } else {
        ctx.field()
            .selection_set()
            .find(|selection| selection.name() == "returning")
    };

    // Several updates, each with its own filter, applied in the order given.
    // They share the operation's transaction like any other write, which is
    // the whole difference from sending them one at a time: either all of them
    // happened or none did.
    if mutation_type == MutationType::UpdateMany {
        let updates = ctx
            .args
            .try_get("updates")
            .ok()
            .map(|v| accessor_to_json(&v))
            .unwrap_or(serde_json::Value::Null);
        let serde_json::Value::Array(entries) = updates else {
            return Err(async_graphql::Error::new(
                "\"updates\" takes a list of {where, _set, …} objects",
            ));
        };
        // Every update is put to the permission's webhook before the first
        // is made, as the `updates` argument the client wrote.
        crate::validate::check(
            gql_ctx,
            names.as_ref(),
            schema_name,
            table_name,
            crate::role::Verb::Update,
            || entries.clone(),
        )
        .await?;
        let column_types = column_types_of(&gql_ctx.schema_cache, schema_name, table_name).await;
        let mut answers: Vec<FieldValue<'_>> = Vec::with_capacity(entries.len());
        for entry in entries {
            let serde_json::Value::Object(entry) = entry else {
                return Err(async_graphql::Error::new(
                    "each update is an object of {where, _set, …}",
                ));
            };
            let operators: Vec<(&'static str, serde_json::Value)> = UPDATE_OPERATORS
                .iter()
                .filter_map(|name| entry.get(*name).map(|value| (*name, value.clone())))
                .filter(|(_, value)| !value.is_null())
                .collect();
            let rows = execute_update(
                pool,
                gql_ctx,
                schema_name,
                table_name,
                &type_name,
                operators,
                column_types.clone(),
                // Narrowed to the rows this role may change, as every other
                // update is: `update_x_many` is several updates, not a way
                // around the permission on one.
                and_predicates(
                    entry.get("where").cloned(),
                    permission_filter(
                        &gql_ctx.caller(),
                        names.as_ref(),
                        schema_name,
                        table_name,
                        crate::role::Verb::Update,
                    )?,
                )?,
                relationships.as_ref(),
                names.as_ref(),
            )
            .await?;
            let affected = rows.len();
            let rows = match returning {
                Some(returning) if !rows.is_empty() => {
                    reread_returning(
                        pool,
                        gql_ctx,
                        schema_name,
                        table_name,
                        &type_name,
                        rows,
                        returning,
                        relationships.as_ref(),
                        names.as_ref(),
                        max_rows,
                    )
                    .await?
                }
                _ => rows,
            };
            answers.extend(mutation_result(rows, affected, false));
        }
        return Ok(Some(FieldValue::list(answers)));
    }

    let (result, affected) = match mutation_type {
        MutationType::Insert | MutationType::InsertOne => {
            let objects = ctx
                .args
                .try_get("objects")
                .ok()
                .map(|v| accessor_to_json(&v))
                .or_else(|| {
                    // `insert_x_one(object: {...})` is one row spelled without
                    // the list.
                    ctx.args
                        .try_get("object")
                        .ok()
                        .map(|v| serde_json::Value::Array(vec![accessor_to_json(&v)]))
                })
                .unwrap_or_else(|| serde_json::Value::Array(vec![]));

            let guard = gql_ctx
                .schema_cache
                .get()
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let cache = guard
                .as_ref()
                .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
            // Where this write is, in the document the client sent. The
            // field as it was written -- an alias if there was one, since that
            // is what names this selection.
            let here = format!(
                "$.selectionSet.{}",
                ctx.ctx.field().alias().unwrap_or(ctx.ctx.field().name())
            );
            // `insert_x(objects: [...])` against `insert_x_one(object: {...})`:
            // the same write under two spellings, and the path says which.
            let named = match mutation_type {
                MutationType::InsertOne => "object",
                _ => "objects",
            };
            let context = InsertContext {
                on_conflict: ctx
                    .args
                    .try_get("on_conflict")
                    .ok()
                    .map(|v| accessor_to_json(&v))
                    .filter(|v| !v.is_null()),
                cache,
                relationships: relationships.as_ref(),
                type_names: type_names.as_ref(),
                names: names.as_ref(),
                caller: gql_ctx.caller(),
                // Filled in per row by `execute_insert`, which is where the
                // index is known.
                row: String::new(),
                objects: format!("{}.args.{}", here, named),
                conflict: format!("{}.args.on_conflict", here),
            };

            // The rows, and the rows nested in them, each put to its own
            // table's webhook before any of them is written.
            for ((schema, table), rows) in
                rows_by_table(schema_name, table_name, &objects, &context)
            {
                crate::validate::check(
                    gql_ctx,
                    names.as_ref(),
                    &schema,
                    &table,
                    crate::role::Verb::Insert,
                    || rows,
                )
                .await?;
            }

            execute_insert(
                pool,
                gql_ctx,
                schema_name,
                table_name,
                objects,
                &context,
                mutation_type == MutationType::InsertOne,
            )
            .await?
        }
        // `UpdateMany` answered above: it is a list of responses rather than
        // one, so it does not share this shape.
        MutationType::UpdateMany | MutationType::Update | MutationType::UpdateByPk => {
            // `_set` replaces, the others read the column they write. A client
            // may send more than one, so all of them are collected rather than
            // the first that happens to be present.
            let operators: Vec<(&'static str, serde_json::Value)> = UPDATE_OPERATORS
                .iter()
                .filter_map(|name| {
                    ctx.args
                        .try_get(name)
                        .ok()
                        .map(|v| (*name, accessor_to_json(&v)))
                })
                .filter(|(_, value)| !value.is_null())
                .collect();

            let where_clause = if mutation_type == MutationType::UpdateByPk {
                Some(pk_where_from_args(
                    ctx,
                    schema_name,
                    table_name,
                    pk_columns,
                    names.as_ref(),
                )?)
            } else {
                ctx.args.try_get("where").ok().map(|v| accessor_to_json(&v))
            };
            // The arguments as the client wrote them, which is what Hasura
            // sends: the operators, and the rows they were aimed at.
            crate::validate::check(
                gql_ctx,
                names.as_ref(),
                schema_name,
                table_name,
                crate::role::Verb::Update,
                || {
                    let mut written: serde_json::Map<String, serde_json::Value> = operators
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.clone()))
                        .collect();
                    written.extend(aimed_at(
                        mutation_type == MutationType::UpdateByPk,
                        where_clause.as_ref(),
                    ));
                    vec![serde_json::Value::Object(written)]
                },
            )
            .await?;
            // Which rows this role may change, beside which rows the request
            // asked to change. A by-key update is narrowed too: naming the key
            // of a row the permission withholds must not be a way to reach it.
            let where_clause = and_predicates(
                where_clause,
                permission_filter(
                    &gql_ctx.caller(),
                    names.as_ref(),
                    schema_name,
                    table_name,
                    crate::role::Verb::Update,
                )?,
            )?;

            execute_update(
                pool,
                gql_ctx,
                schema_name,
                table_name,
                &type_name,
                operators,
                column_types_of(&gql_ctx.schema_cache, schema_name, table_name).await,
                where_clause,
                relationships.as_ref(),
                names.as_ref(),
            )
            .await
            .map(|rows| {
                let count = rows.len();
                (rows, count)
            })?
        }
        MutationType::Delete | MutationType::DeleteByPk => {
            let where_clause = if mutation_type == MutationType::DeleteByPk {
                Some(pk_where_from_args(
                    ctx,
                    schema_name,
                    table_name,
                    pk_columns,
                    names.as_ref(),
                )?)
            } else {
                ctx.args.try_get("where").ok().map(|v| accessor_to_json(&v))
            };
            crate::validate::check(
                gql_ctx,
                names.as_ref(),
                schema_name,
                table_name,
                crate::role::Verb::Delete,
                || {
                    vec![serde_json::Value::Object(aimed_at(
                        mutation_type == MutationType::DeleteByPk,
                        where_clause.as_ref(),
                    ))]
                },
            )
            .await?;
            let where_clause = and_predicates(
                where_clause,
                permission_filter(
                    &gql_ctx.caller(),
                    names.as_ref(),
                    schema_name,
                    table_name,
                    crate::role::Verb::Delete,
                )?,
            )?;

            execute_delete(
                pool,
                gql_ctx,
                schema_name,
                table_name,
                &type_name,
                where_clause,
                returning,
                relationships.as_ref(),
                names.as_ref(),
                max_rows,
            )
            .await
            .map(|rows| {
                let count = rows.len();
                (rows, count)
            })?
        }
    };

    let is_delete = matches!(
        mutation_type,
        MutationType::Delete | MutationType::DeleteByPk
    );
    let result = match returning {
        Some(returning) if !result.is_empty() && !is_delete => {
            reread_returning(
                pool,
                gql_ctx,
                schema_name,
                table_name,
                &type_name,
                result,
                returning,
                relationships.as_ref(),
                names.as_ref(),
                max_rows,
            )
            .await?
        }
        _ => result,
    };

    Ok(mutation_result(result, affected, by_key))
}

/// Which rows a write was aimed at, as an input check is told it: `where` as
/// the client wrote it, or `pk_columns` for a write by key.
///
/// A key arrives here already turned into a predicate, `{id: {_eq: 1}}`, and
/// Hasura sends the key itself, `{id: 1}`.
fn aimed_at(
    by_key: bool,
    predicate: Option<&serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut aimed = serde_json::Map::new();
    match (by_key, predicate) {
        (true, Some(serde_json::Value::Object(key))) => {
            let columns: serde_json::Map<String, serde_json::Value> = key
                .iter()
                .map(|(column, test)| {
                    let value = test.get("_eq").cloned().unwrap_or_else(|| test.clone());
                    (column.clone(), value)
                })
                .collect();
            aimed.insert("pk_columns".to_string(), columns.into());
        }
        (_, Some(predicate)) if !predicate.is_null() => {
            aimed.insert("where".to_string(), predicate.clone());
        }
        _ => {}
    }
    aimed
}

/// The rows an insert writes, by the table each goes to: the rows given, and
/// every row nested in them under a relationship.
///
/// Each row is as the client wrote it, nested rows included, which is what
/// Hasura sends a table's webhook. The table asked for comes first and the
/// rest follow in the order they are met. A value that is not the shape an
/// insert takes is left out here and refused where it is written.
fn rows_by_table(
    schema_name: &str,
    table_name: &str,
    objects: &serde_json::Value,
    context: &InsertContext<'_>,
) -> Vec<((String, String), Vec<serde_json::Value>)> {
    fn walk(
        schema_name: &str,
        table_name: &str,
        rows: &[serde_json::Value],
        context: &InsertContext<'_>,
        found: &mut Vec<((String, String), Vec<serde_json::Value>)>,
        depth: usize,
    ) {
        // Deeper than any insert this server would carry out.
        if rows.is_empty() || depth > 32 {
            return;
        }
        let key = (schema_name.to_string(), table_name.to_string());
        match found.iter_mut().find(|(table, _)| *table == key) {
            Some((_, all)) => all.extend(rows.iter().cloned()),
            None => found.push((key.clone(), rows.to_vec())),
        }
        let relationships: &[RelationshipField] = context
            .type_names
            .get(&key)
            .and_then(|name| context.relationships.get(name))
            .map_or(&[], |all| all.as_slice());
        for row in rows {
            let Some(row) = row.as_object() else { continue };
            for (field, value) in row {
                let Some(relationship) = relationships.iter().find(|r| r.name == *field) else {
                    continue;
                };
                if value.is_null() {
                    continue;
                }
                let Ok(plan) = postrust_core::embed::EmbedPlan::resolve(
                    &relationship.relationship,
                    context.cache,
                ) else {
                    continue;
                };
                let data = value.get("data").unwrap_or(value);
                let nested: Vec<serde_json::Value> = match data {
                    serde_json::Value::Array(all) => all.clone(),
                    serde_json::Value::Object(_) => vec![data.clone()],
                    _ => continue,
                };
                walk(
                    &plan.foreign_schema,
                    &plan.foreign_table,
                    &nested,
                    context,
                    found,
                    depth + 1,
                );
            }
        }
    }

    let rows: Vec<serde_json::Value> = match objects {
        serde_json::Value::Array(all) => all.clone(),
        serde_json::Value::Object(_) => vec![objects.clone()],
        _ => Vec::new(),
    };
    let mut found = Vec::new();
    walk(schema_name, table_name, &rows, context, &mut found, 0);
    found
}

/// The transaction this operation's writes share, opening it if this is the
/// first one.
///
/// Held for the length of the write, and settled by whoever answers the
/// request -- see [`crate::context::SharedWrite`]. Mutation root fields are
/// resolved one after another, so the lock is never contended; it is what
/// makes the transaction reachable from a resolver that owns nothing.
async fn write_tx<'a>(
    gql_ctx: &'a GraphQLContext,
    pool: &PgPool,
) -> Result<
    tokio::sync::MutexGuard<'a, Option<sqlx::Transaction<'static, sqlx::Postgres>>>,
    async_graphql::Error,
> {
    let mut guard = gql_ctx.write.lock().await;
    if guard.is_none() {
        *guard = Some(begin_with_session(pool, gql_ctx).await?);
    }
    Ok(guard)
}

/// Begin a transaction that runs as this request's caller.
///
/// Every transaction GraphQL opens starts here -- a query's, an aggregate's,
/// a federated entity lookup's, a subscription's re-read, and the one a
/// mutation's writes share -- and each is set up by the request's
/// [`postrust_core::Session`], the same statements REST's transactions start
/// with. See [`GraphQLContext::session`] for what goes in and why.
///
/// This used to be written out here: the settings in one `set_config`, then
/// `SET LOCAL ROLE`. It differed from REST in what it left out -- a role's own
/// `statement_timeout` and isolation level, `PGRST_DB_TX_ISOLATION`, the
/// `search_path`, `app.settings.*` -- and in the order, which put the role
/// last. The session sets the role inside the one statement, after the
/// settings PostgREST puts before it and before the claims and the `hasura.*`
/// variables; every one of those is a setting any role may set on itself, so
/// they are set as the caller as readily as they were as the authenticator.
async fn begin_with_session(
    pool: &PgPool,
    gql_ctx: &GraphQLContext,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, async_graphql::Error> {
    let mut tx = pool.begin().await?;
    gql_ctx.session().apply_sqlx(&mut tx).await?;
    Ok(tx)
}

/// Render a row as JSON, with any shape column rendered as GeoJSON.
///
/// PostgreSQL's text form for a geometry is WKB hex --
/// `0103000020E6100000…` -- which is what `row_to_json` puts in the response
/// and is not what any client can read. Hasura answers GeoJSON, and a client
/// migrating from it parses GeoJSON.
///
/// The shape columns are merged over the row rather than replacing the
/// projection, so a table with no shape column produces exactly the SQL it did
/// before and one with three needs no list of the others.
fn row_json(expr: &str, column_types: &HashMap<String, String>) -> String {
    let mut shapes: Vec<(&String, &String)> = column_types
        .iter()
        .filter(|(_, pg_type)| matches!(pg_type.as_str(), "geometry" | "geography"))
        .collect();
    if shapes.is_empty() {
        return format!("row_to_json({})", expr);
    }
    shapes.sort();

    let overrides: Vec<String> = shapes
        .iter()
        .map(|(name, _)| {
            format!(
                // Option 4 asks PostGIS for the long-form CRS member --
                // `urn:ogc:def:crs:EPSG::4326` -- which Hasura includes and
                // which a client round-tripping a shape needs in order to
                // write it back where it came from. PostGIS emits it only
                // where the geometry has an SRID to report.
                "{}, ST_AsGeoJSON({}.{}, 9, 4)::jsonb",
                postrust_sql::quote_literal(name),
                expr,
                postrust_sql::escape_ident(name)
            )
        })
        .collect();
    format!(
        "(to_jsonb({}) || jsonb_build_object({}))",
        expr,
        overrides.join(", ")
    )
}

/// Execute a SQL query and return results as serde_json::Value.
/// We keep data as serde_json::Value so field resolvers can use try_downcast_ref.
async fn execute_query_on(
    conn: &mut sqlx::PgConnection,
    sql: &str,
    params: &[serde_json::Value],
) -> Result<Vec<serde_json::Value>, async_graphql::Error> {
    use sqlx::Row;

    trace!("Executing SQL: {}", sql);

    // Execute query
    let query = statement(sql, params);
    let rows = query.fetch_all(&mut *conn).await.map_err(database_error)?;

    // Return raw JSON values - don't convert to async_graphql::Value
    // This allows field resolvers to use try_downcast_ref::<serde_json::Value>()
    let results: Vec<serde_json::Value> = rows
        .into_iter()
        .filter_map(|row| row.try_get::<serde_json::Value, _>(0).ok())
        .collect();

    Ok(results)
}

/// Refuse a GeoJSON document PostGIS would accept and should not.
///
/// `ST_GeomFromGeoJSON` will build a "Polygon" from three points that do not
/// meet, and a "LineString" from one point -- neither of which is a shape, and
/// both of which are then stored and read back as though they were. Hasura
/// checks the document before it reaches the database, refuses with
/// `parse-failed`, and says which rule was broken; the messages here are its
/// messages, because a client that reports them to a user is reporting text it
/// already ships.
///
/// A value that is not an object is left alone: a string in a geometry column
/// is WKT or WKB hex, which is a different thing entirely.
fn check_geojson(value: &serde_json::Value) -> Result<(), async_graphql::Error> {
    fn refuse<T>(message: &str) -> Result<T, async_graphql::Error> {
        Err(coded_error("parse-failed", message))
    }

    fn position(
        value: &serde_json::Value,
    ) -> Result<&Vec<serde_json::Value>, async_graphql::Error> {
        match value.as_array() {
            Some(items) if items.len() >= 2 && items.iter().all(|i| i.is_number()) => Ok(items),
            _ => refuse("A Position needs at least 2 elements"),
        }
    }

    fn positions(
        value: Option<&serde_json::Value>,
        least: usize,
        what: &str,
    ) -> Result<Vec<Vec<serde_json::Value>>, async_graphql::Error> {
        let items = match value.and_then(|v| v.as_array()) {
            Some(items) => items,
            None => return refuse(&format!("A {} needs at least {} Positions", what, least)),
        };
        if items.len() < least {
            return refuse(&format!("A {} needs at least {} Positions", what, least));
        }
        items.iter().map(|item| position(item).cloned()).collect()
    }

    fn ring(value: &serde_json::Value) -> Result<(), async_graphql::Error> {
        let points = positions(Some(value), 4, "LinearRing")?;
        match (points.first(), points.last()) {
            (Some(first), Some(last)) if first == last => Ok(()),
            _ => refuse("the first and last locations have to be equal for a LinearRing"),
        }
    }

    fn polygon(value: &serde_json::Value) -> Result<(), async_graphql::Error> {
        let Some(rings) = value.as_array() else {
            return refuse("A LinearRing needs at least 4 Positions");
        };
        rings.iter().try_for_each(ring)
    }

    let serde_json::Value::Object(map) = value else {
        return Ok(());
    };
    let Some(kind) = map.get("type").and_then(|v| v.as_str()) else {
        return Ok(());
    };
    let coordinates = map.get("coordinates");
    match kind {
        "Point" => {
            position(coordinates.unwrap_or(&serde_json::Value::Null))?;
        }
        "MultiPoint" => {
            positions(coordinates, 0, "MultiPoint")?;
        }
        "LineString" => {
            positions(coordinates, 2, "LineString")?;
        }
        "MultiLineString" => {
            for line in coordinates.and_then(|v| v.as_array()).into_iter().flatten() {
                positions(Some(line), 2, "LineString")?;
            }
        }
        "Polygon" => polygon(coordinates.unwrap_or(&serde_json::Value::Null))?,
        "MultiPolygon" => {
            for one in coordinates.and_then(|v| v.as_array()).into_iter().flatten() {
                polygon(one)?;
            }
        }
        "GeometryCollection" => {
            for geometry in map
                .get("geometries")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                check_geojson(geometry)?;
            }
        }
        other => return refuse(&format!("unexpected geometry type: {}", other)),
    }
    Ok(())
}

/// The call that produces a computed field's value.
///
/// Two spellings of the same row, because the two calls need different ones.
/// A positional call takes `alias.*`, which is what a qualified table can be
/// written as; a named call takes the row as one value, which only a bare
/// alias is. Named notation is needed exactly where a session argument is,
/// since the row is then not the only parameter and may not be the first.
fn computed_call(
    definition: &postrust_core::schema_cache::ComputedColumn,
    row: &str,
    row_by_name: &str,
) -> String {
    let function = format!(
        "{}.{}",
        postrust_sql::escape_ident(&definition.function.schema),
        postrust_sql::escape_ident(&definition.function.name)
    );
    match (&definition.session_argument, &definition.row_argument) {
        (Some(session), Some(row_argument)) => format!(
            "{}({} => {}, {} => {})",
            function,
            postrust_sql::escape_ident(row_argument),
            row_by_name,
            postrust_sql::escape_ident(session),
            SESSION_ARGUMENT
        ),
        _ => format!("{}({})", function, row),
    }
}

/// What a `hasura_session` argument is given.
///
/// The session document, read from the setting [`GraphQLContext::session`]
/// writes.
/// `current_setting`'s second argument makes a missing setting null rather than
/// an error, which is the case of a request with no session at all.
const SESSION_ARGUMENT: &str = "coalesce(current_setting('hasura.session', true), '{}')::json";

/// Everything an update may be told to do, in the order the schema declares
/// them. Read by both spellings: one update, and one of many.
const UPDATE_OPERATORS: [&str; 7] = [
    "_set",
    "_inc",
    "_append",
    "_prepend",
    "_delete_key",
    "_delete_elem",
    "_delete_at_path",
];

/// What a read table is called inside its own query.
///
/// See [`WRITTEN_ROW`]: the row a query passes to a computed field has to be
/// named, and a table's qualified name is not a name a row can be written
/// under.
const READ_ROW: &str = "pgrst_src";

/// What a written table is called inside its own statement.
///
/// See [`WhereScope::under_alias`]: the row a statement returns has to be
/// named, and a table's own name is read as a column first.
const WRITTEN_ROW: &str = "pgrst_row";

/// The cast a written value needs to reach a column of this type.
///
/// A bound parameter arrives as text. PostgreSQL will coerce it to a numeric
/// or a date on assignment, but not to `jsonb`, an array, or a user-defined
/// type -- `column "details" is of type jsonb but expression is of type text`
/// is what an uncast insert answers. Naming the column's own type covers all
/// of them and changes nothing where the coercion would have worked anyway.
fn write_cast(column_types: &HashMap<String, String>, column: &str) -> String {
    match column_types.get(column) {
        Some(pg_type) => format!("::{}", pg_type),
        None => String::new(),
    }
}

/// The value one column is written with, as it goes over the wire.
///
/// A `json` column holds a JSON value, and `"[]"` is one -- a string whose
/// characters happen to be brackets. Binding the bare text and casting stored
/// an empty array instead, so a client that wrote a string read back a list.
/// The document a column is given is the document it keeps.
fn write_operand(
    column_types: &HashMap<String, String>,
    column: &str,
    value: &serde_json::Value,
) -> serde_json::Value {
    match column_types.get(column).map(String::as_str) {
        Some("json") | Some("jsonb") => match value {
            serde_json::Value::String(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::Bool(_) => serde_json::Value::String(value.to_string()),
            other => other.clone(),
        },
        // An array column takes an array literal. `["a","b"]` is JSON, and
        // PostgreSQL reads a text parameter destined for a `text[]` as
        // `{a,b}` -- `malformed array literal` is what it says about the
        // other spelling.
        Some(pg_type) if is_array_type(pg_type) => match value {
            serde_json::Value::Array(_) => serde_json::Value::String(array_literal(value)),
            other => other.clone(),
        },
        // Its text is every digit that was written, the zeros at the end that
        // give a `numeric` its scale included.
        Some(pg_type) if is_exact_number(pg_type) => match value {
            serde_json::Value::Number(number) if number.as_i64().is_none() => {
                serde_json::Value::String(number.to_string())
            }
            other => other.clone(),
        },
        _ => value.clone(),
    }
}

/// Whether a PostgreSQL type keeps every digit it is given.
fn is_exact_number(pg_type: &str) -> bool {
    let name = pg_type.split('(').next().unwrap_or(pg_type).trim();
    matches!(name, "numeric" | "decimal")
}

/// A null written to a column that takes none, refused in Hasura's words.
///
/// PostgreSQL refuses it too, as a constraint the row broke. Hasura refuses
/// it before there is a row: the column's type has no null in it, so the
/// value is not one the request could have meant.
fn null_refused(column: &postrust_core::schema_cache::Column, path: &str) -> async_graphql::Error {
    let scalar = leaf_scalar_name(&crate::types::pg_type_to_graphql(&column.nominal_type));
    at_path(
        validation_error(format!("unexpected null value for type '{}'", scalar)),
        path,
    )
}

/// The column, if it is one that takes no null.
async fn column_without_null(
    schema_cache: &postrust_core::schema_cache::SchemaCacheRef,
    schema_name: &str,
    table_name: &str,
    column: &str,
) -> Option<postrust_core::schema_cache::Column> {
    let guard = schema_cache.get().await.ok()?;
    let cache = guard.as_ref()?;
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    cache
        .get_table(&qi)?
        .columns
        .values()
        .find(|found| found.name == column && !found.nullable)
        .cloned()
}

/// Whether a PostgreSQL type name is an array.
///
/// Both spellings appear in the catalogue depending on how it was asked:
/// `text[]` from `format_type`, `_text` from `typname`.
fn is_array_type(pg_type: &str) -> bool {
    pg_type.ends_with("[]") || pg_type.starts_with('_')
}

/// A JSON array as PostgreSQL writes one.
///
/// `["a","b"]` becomes `{"a","b"}`. Every element is quoted, so a value
/// containing a comma, a brace or a backslash survives; a null is the unquoted
/// `NULL`, which is the only way to write one.
fn array_literal(value: &serde_json::Value) -> String {
    fn element(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::Null => "NULL".to_string(),
            serde_json::Value::Array(_) => array_literal(value),
            serde_json::Value::String(text) => {
                format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
            }
            other => format!("\"{}\"", other.to_string().replace('"', "\\\"")),
        }
    }
    let items = match value {
        serde_json::Value::Array(items) => items,
        other => return element(other),
    };
    format!(
        "{{{}}}",
        items.iter().map(element).collect::<Vec<_>>().join(",")
    )
}

/// The expression that writes one bound value into one column.
///
/// A cast is enough for almost everything. A shape is the exception: a client
/// sends GeoJSON, which is what Hasura accepts, and `'{"type":"Point",…}'` is
/// not something PostgreSQL will cast to a geometry -- it has a function for
/// reading that, and the function is the only way in.
///
/// Only when the value actually is an object. A string in a geometry column is
/// WKT or WKB hex, which the cast does read, and passing that to
/// `ST_GeomFromGeoJSON` would refuse a perfectly good value.
fn write_expression(
    column_types: &HashMap<String, String>,
    column: &str,
    value: &serde_json::Value,
    placeholder: &str,
) -> String {
    let pg_type = column_types.get(column).map(String::as_str);
    if value.is_object() && matches!(pg_type, Some("geometry") | Some("geography")) {
        return match pg_type {
            Some("geography") => format!("ST_GeomFromGeoJSON({})::geography", placeholder),
            _ => format!("ST_GeomFromGeoJSON({})", placeholder),
        };
    }
    // An amount written as a number is reached through one: PostgreSQL has no
    // cast from `double precision` to `money`, which is what a bound JSON
    // number arrives as, and `numeric` is the type it does take one from. One
    // written as text -- `"$12,344.57"` -- is read by `money` directly, and
    // going through `numeric` would refuse the currency symbol.
    if pg_type == Some("money") && value.is_number() {
        return format!("{}::numeric::money", placeholder);
    }
    format!("{}{}", placeholder, write_cast(column_types, column))
}

/// Every column of a table with the type it is declared as.
async fn column_types_of(
    schema_cache: &postrust_core::schema_cache::SchemaCacheRef,
    schema_name: &str,
    table_name: &str,
) -> HashMap<String, String> {
    let Ok(guard) = schema_cache.get().await else {
        return HashMap::new();
    };
    let Some(cache) = guard.as_ref() else {
        return HashMap::new();
    };
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    match cache.get_table(&qi) {
        Some(table) => table
            .columns
            .values()
            .map(|c| (c.name.clone(), c.nominal_type.clone()))
            .collect(),
        None => HashMap::new(),
    }
}

/// Insert one row, and any rows nested inside it.
///
/// Hasura writes a parent and its children in one mutation:
///
/// ```graphql
/// insert_article(objects: [{title: "x", author: {data: {name: "y"}}}])
/// ```
///
/// Which row goes first follows from which side holds the key. A relationship
/// to one row is reached through a column of *this* table, so the related row
/// is inserted first and its key is what this row's column is set to. A
/// relationship to many rows is reached through a column of *theirs*, so this
/// row goes first and each child's column is set from it.
///
/// Everything runs in the transaction the caller opened, so a child that
/// cannot be written takes the parent with it -- which is what writing them in
/// one mutation means.
fn insert_row<'life>(
    conn: &'life mut sqlx::PgConnection,
    schema_name: &'life str,
    table_name: &'life str,
    object: serde_json::Map<String, serde_json::Value>,
    context: &'life InsertContext<'life>,
    written_count: &'life mut usize,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<serde_json::Value, async_graphql::Error>>
            + Send
            + 'life,
    >,
> {
    Box::pin(async move {
        use sqlx::Row;

        let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
        let table = context.cache.get_table(&qi).ok_or_else(|| {
            async_graphql::Error::new(format!("unknown table \"{}\"", table_name))
        })?;
        let column_types: HashMap<String, String> = table
            .columns
            .values()
            .map(|c| (c.name.clone(), c.nominal_type.clone()))
            .collect();

        // A key that is a relationship rather than a column is a nested write.
        let type_name = context
            .type_names
            .get(&(schema_name.to_string(), table_name.to_string()));
        let relationships: &[RelationshipField] = type_name
            .and_then(|name| context.relationships.get(name))
            .map(|r| r.as_slice())
            .unwrap_or(&[]);

        let mut columns = serde_json::Map::new();
        type Nested<'r> = (
            &'r RelationshipField,
            serde_json::Value,
            Option<serde_json::Value>,
        );
        let mut to_one: Vec<Nested> = Vec::new();
        let mut to_many: Vec<Nested> = Vec::new();

        for (key, value) in object {
            match relationships.iter().find(|r| r.name == key) {
                None => {
                    // A written value is keyed by the field it was sent under;
                    // the statement is written in the table's own columns.
                    let column = table_column_for(context.names, table, &key).to_string();
                    if value.is_null() {
                        let found = table.columns.values().find(|found| found.name == column);
                        if let Some(found) = found.filter(|found| !found.nullable) {
                            return Err(null_refused(found, &format!("{}.{}", context.row, key)));
                        }
                    }
                    columns.insert(column, value);
                }
                Some(_) if value.is_null() => {
                    // `author: null` is a row with no author, not a row whose
                    // author is a null object. A client writing one insert for
                    // both cases sends the relationship either way.
                    continue;
                }
                Some(relationship) => {
                    // `{data: {...}}` for one row, `{data: [{...}]}` for many,
                    // and an `on_conflict` beside either -- a nested row is
                    // upserted the same way a top-level one is.
                    let (data, conflict) = match &value {
                        serde_json::Value::Object(map) => (
                            map.get("data").cloned().unwrap_or(value.clone()),
                            map.get("on_conflict").cloned().filter(|v| !v.is_null()),
                        ),
                        other => (other.clone(), None),
                    };
                    // Which row goes first follows from which side holds the
                    // key, not from how many rows there are. A one-to-one
                    // whose child key *is* the parent's -- `author_detail.id`
                    // referencing `author.id` -- is one row either way, and
                    // the parent still has to be written before there is a key
                    // to give it.
                    if child_holds_the_key(&relationship.relationship) {
                        to_many.push((relationship, data, conflict));
                    } else {
                        to_one.push((relationship, data, conflict));
                    }
                }
            }
        }

        // A shape is checked before it is written, since PostGIS would build
        // one from a document that is not a shape.
        for (column, value) in &columns {
            if matches!(
                column_types.get(column).map(String::as_str),
                Some("geometry") | Some("geography")
            ) {
                // Under the name the client wrote it under, which is the
                // exposed one rather than the column's where they differ.
                check_geojson(value).map_err(|error| {
                    let field = context
                        .names
                        .column(schema_name, table_name, column)
                        .unwrap_or(column);
                    at_path(error, &format!("{}.{}", context.row, field))
                })?;
            }
        }

        // The rows this one points at, first: this row's own column carries
        // their key.
        for (relationship, data, conflict) in to_one {
            let plan =
                postrust_core::embed::EmbedPlan::resolve(&relationship.relationship, context.cache)
                    .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let serde_json::Value::Object(child) = data else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" takes an object to insert",
                    relationship.name
                )));
            };
            // Writing the related row is what fills this row's key column in,
            // so a value already written there is a second answer to the same
            // question and one of them would be silently discarded.
            for (local, _) in &plan.columns {
                if columns.get(local).is_some_and(|v| !v.is_null()) {
                    return Err(at_path(
                        validation_error(format!(
                            "cannot insert object relationship \"{}\" as \"{}\" column \
                             values are already determined",
                            relationship.name, local
                        )),
                        &format!("{}.{}", context.row, relationship.name),
                    ));
                }
            }
            // A to-one row is written under the relationship's own name:
            // `...objects[0].author.data`, and its `on_conflict` beside it.
            let under = format!("{}.{}", context.row, relationship.name);
            let nested = InsertContext {
                on_conflict: conflict,
                cache: context.cache,
                relationships: context.relationships,
                type_names: context.type_names,
                names: context.names,
                caller: context.caller,
                row: format!("{}.data", under),
                objects: format!("{}.data", under),
                conflict: format!("{}.on_conflict", under),
            };
            let written = insert_row(
                conn,
                &plan.foreign_schema,
                &plan.foreign_table,
                child,
                &nested,
                written_count,
            )
            .await?;
            for (local, foreign) in &plan.columns {
                if let Some(value) = written.get(foreign) {
                    columns.insert(local.clone(), value.clone());
                }
            }
        }

        // What the server fills in regardless of what was sent. Applied after
        // the nested rows have contributed their keys and before the columns
        // are counted, because a preset is a column this statement writes --
        // and applied *over* the request, since a preset the client could
        // override is not a preset.
        for (column, value) in crate::role::presets(
            &context.caller,
            context.names,
            schema_name,
            table_name,
            crate::role::Verb::Insert,
        )
        .map_err(|fault| refused(&fault, crate::role::Verb::Insert))?
        {
            columns.insert(column, value);
        }

        // `ON CONFLICT` says which uniqueness is being resolved against and
        // what to do about it. An empty `update_columns` is `DO NOTHING`,
        // which is how a client says "leave the row that is already there".
        // The columns this statement writes, settled before the conflict
        // clause so a predicate on it can number its parameters after theirs.
        let column_names: Vec<&str> = columns.keys().map(|k| k.as_str()).collect();
        let mut conflict_values: Vec<serde_json::Value> = Vec::new();
        // Whether the statement may overwrite a row rather than add one, and
        // the value it leaves in `OVERWRITE_SETTING` when it does.
        let mut overwrites = false;
        let mut overwrite_mark: Option<String> = None;
        let conflict_sql = match &context.on_conflict {
            Some(serde_json::Value::Object(spec)) => {
                let constraint = spec.get("constraint").and_then(|v| v.as_str());
                let Some(constraint) = constraint else {
                    return Err(async_graphql::Error::new(
                        "on_conflict needs a constraint to resolve against",
                    ));
                };
                if !table
                    .unique_constraints
                    .iter()
                    .any(|(name, _)| name == constraint)
                {
                    return Err(async_graphql::Error::new(format!(
                        "\"{}\" is not a unique constraint of \"{}\"",
                        constraint, table_name
                    )));
                }
                let updates: Vec<&str> = spec
                    .get("update_columns")
                    .and_then(|v| v.as_array())
                    .map(|items| items.iter().filter_map(|i| i.as_str()).collect())
                    .unwrap_or_default();
                // The member that stands for the columns this role has none
                // of. It is in the enum so that `on_conflict` exists at all;
                // naming it is the one thing it cannot be used for.
                if updates.contains(&PLACEHOLDER_COLUMN) {
                    return Err(at_path(
                        coded_error("validation-failed", "erroneous column name"),
                        &context.conflict,
                    ));
                }

                if updates.is_empty() {
                    format!(
                        " ON CONFLICT ON CONSTRAINT {} DO NOTHING",
                        postrust_sql::escape_ident(constraint)
                    )
                } else {
                    overwrites = true;
                    // An `ON CONFLICT DO UPDATE` is an update, so the update
                    // permission's presets are written here too -- and a
                    // column a preset writes does not also take its value from
                    // `EXCLUDED`, which is what "a preset overrides the
                    // request" means on this side.
                    let preset = crate::role::presets(
                        &context.caller,
                        context.names,
                        schema_name,
                        table_name,
                        crate::role::Verb::Update,
                    )
                    .map_err(|fault| refused(&fault, crate::role::Verb::Update))?;

                    // Numbered after the row's own values and before the
                    // predicate below, because `SET` is written before `WHERE`
                    // and the parameters are bound in the order they appear.
                    let mut param_idx = column_names.len() + 1;
                    let mut assignments: Vec<String> =
                        Vec::with_capacity(preset.len() + updates.len());
                    for (column, value) in &preset {
                        assignments.push(format!(
                            "{} = {}",
                            postrust_sql::escape_ident(column),
                            write_expression(
                                &column_types,
                                column,
                                value,
                                &format!("${}", param_idx)
                            )
                        ));
                        conflict_values.push(write_operand(&column_types, column, value));
                        param_idx += 1;
                    }
                    for field in &updates {
                        let column = table_column_for(context.names, table, field);
                        if preset.iter().any(|(written, _)| written == column) {
                            continue;
                        }
                        assignments.push(format!(
                            "{} = EXCLUDED.{}",
                            postrust_sql::escape_ident(column),
                            postrust_sql::escape_ident(column)
                        ));
                    }
                    // `where` on an upsert decides whether the row that is
                    // already there is overwritten -- "only if what I am
                    // writing is newer". It reads the existing row, which is
                    // what the statement's alias names.
                    //
                    // The update permission's own filter is ANDed into it: an
                    // upsert that overwrites a row is an update, and a role
                    // that may not update a row may not reach it by inserting
                    // over it. Compiling that filter is also where a session
                    // variable it names and the caller does not carry is
                    // noticed -- which is the answer Hasura gives before it
                    // writes anything.
                    let granted = permission_filter(
                        &context.caller,
                        context.names,
                        schema_name,
                        table_name,
                        crate::role::Verb::Update,
                    )?;
                    let requested = spec.get("where").filter(|f| !f.is_null()).cloned();
                    let condition = match and_predicates(requested, granted)? {
                        Some(filter) => {
                            let filter = &filter;
                            let type_name = context
                                .type_names
                                .get(&(schema_name.to_string(), table_name.to_string()))
                                .map(String::as_str)
                                .unwrap_or(table_name);
                            let scope = WhereScope::table(
                                schema_name,
                                table_name,
                                type_name,
                                context.names,
                            )
                            .under_alias(WRITTEN_ROW)
                            .with_resolution(context.cache, context.relationships)
                            // The request's half follows relationships as the
                            // caller; the permission's half is marked, and is
                            // compiled as the server.
                            .for_caller(context.caller);
                            let mut alias_counter = 0usize;
                            build_condition(
                                filter,
                                &scope,
                                &mut param_idx,
                                &mut conflict_values,
                                &mut alias_counter,
                            )?
                        }
                        None => None,
                    };
                    // Where the update permission has a check, the statement
                    // says which write it turned out to be. This is evaluated
                    // only for a row that is already there, and what it sets
                    // is read back in `RETURNING` -- see the check below.
                    let checked = crate::role::write_check(
                        &context.caller,
                        context.names,
                        schema_name,
                        table_name,
                        crate::role::Verb::Update,
                    )
                    .map_err(|fault| refused(&fault, crate::role::Verb::Update))?
                    .is_some();
                    let marked = checked.then(|| {
                        let mark = OVERWRITE_MARK
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            .to_string();
                        conflict_values.push(serde_json::Value::String(mark.clone()));
                        overwrite_mark = Some(mark);
                        format!(
                            "set_config('{}', ${}::text, true) IS NOT NULL",
                            OVERWRITE_SETTING, param_idx
                        )
                    });
                    let condition = match (marked, condition) {
                        (None, None) => String::new(),
                        (Some(only), None) | (None, Some(only)) => format!(" WHERE {}", only),
                        (Some(marked), Some(condition)) => {
                            format!(" WHERE {} AND ({})", marked, condition)
                        }
                    };
                    format!(
                        " ON CONFLICT ON CONSTRAINT {} DO UPDATE SET {}{}",
                        postrust_sql::escape_ident(constraint),
                        assignments.join(", "),
                        condition
                    )
                }
            }
            _ => String::new(),
        };

        // The row this statement writes, as `RETURNING` names it. Not the
        // table's own name: qualifying it reads as a column of a table called
        // `public`, which is what `missing FROM-clause entry for table
        // "public"` means, and leaving it bare reads as a column of the table
        // where one shares the name.
        let qualified_table = postrust_sql::escape_ident(WRITTEN_ROW);

        // What the written row has to satisfy for the write to stand,
        // evaluated in `RETURNING` against the row as written. Its parameters
        // are numbered after the values and the conflict clause, since
        // `RETURNING` is last.
        let check_scope = WhereScope::for_alias(
            schema_name,
            table_name,
            WRITTEN_ROW,
            context
                .type_names
                .get(&(schema_name.to_string(), table_name.to_string()))
                .map(String::as_str)
                .unwrap_or(table_name),
            context.cache,
            context.relationships,
            context.names,
        );
        let (check_sql, check_values) = {
            let mut values = Vec::new();
            let mut param_idx = column_names.len() + conflict_values.len() + 1;
            let mut alias_counter = 0usize;
            let mut compile = |verb| -> Result<Option<String>, async_graphql::Error> {
                let check = crate::role::write_check(
                    &context.caller,
                    context.names,
                    schema_name,
                    table_name,
                    verb,
                )
                .map_err(|fault| refused(&fault, verb))?;
                match check {
                    None => Ok(None),
                    Some(check) => build_condition(
                        &check,
                        &check_scope,
                        &mut param_idx,
                        &mut values,
                        &mut alias_counter,
                    ),
                }
            };
            let inserted = compile(crate::role::Verb::Insert)?;
            // `ON CONFLICT DO UPDATE` writes one of two rows, and which one is
            // known only once it is written: a new row answers to the insert
            // permission's check and an overwritten one to the update
            // permission's. The conflict clause's `WHERE` is evaluated only
            // for a row that is already there, and leaves this statement's
            // own mark in a transaction-local setting when it is; a row the
            // statement inserted never sets it, and a mark left by an earlier
            // statement of the transaction is not this one's. Not `xmax = 0`,
            // which is how Hasura tells them apart: PostgreSQL 12 and later
            // refuse a system column in the `RETURNING` of an insert through
            // a partitioned table. An update permission with no check leaves
            // the insert check deciding both, which is Hasura's rule; one
            // whose check is `{}` is read the same way, which is stricter.
            let updated = match overwrites {
                true => compile(crate::role::Verb::Update)?,
                false => None,
            };
            let check = match (inserted, updated, &overwrite_mark) {
                (inserted, Some(updated), Some(mark)) => {
                    values.push(serde_json::Value::String(mark.clone()));
                    Some(format!(
                        "CASE WHEN current_setting('{}', true) = ${}::text \
                         THEN ({}) ELSE ({}) END",
                        OVERWRITE_SETTING,
                        param_idx,
                        updated,
                        inserted.as_deref().unwrap_or("true")
                    ))
                }
                (inserted, _, _) => inserted,
            };
            match check {
                None => (String::new(), Vec::new()),
                Some(sql) => (
                    format!(
                        ", ({}) AS {}",
                        sql,
                        postrust_sql::escape_ident(CHECK_COLUMN)
                    ),
                    values,
                ),
            }
        };

        let names = column_names;
        let written = if names.is_empty() {
            // Every column defaulted. `DEFAULT VALUES` is how SQL says that;
            // an empty column list is a syntax error.
            let sql = format!(
                "INSERT INTO {}.{} AS {} DEFAULT VALUES{} RETURNING {}{}",
                postrust_sql::escape_ident(schema_name),
                postrust_sql::escape_ident(table_name),
                qualified_table,
                conflict_sql,
                written_row_json(
                    context.names,
                    schema_name,
                    table_name,
                    &qualified_table,
                    &column_types
                ),
                check_sql
            );
            statement(sql, conflict_values.iter().chain(&check_values))
                .fetch_optional(&mut *conn)
                .await
                // A constraint the write violated is reported against the rows
                // the statement was given, which is where Hasura reports it.
                .map_err(|error| at_path(database_error(error), &context.objects))?
        } else {
            let placeholders: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, column)| {
                    let placeholder = format!("${}", i + 1);
                    match columns.get(*column) {
                        Some(value) => write_expression(&column_types, column, value, &placeholder),
                        None => placeholder,
                    }
                })
                .collect();
            let sql = format!(
                "INSERT INTO {}.{} AS {} ({}) VALUES ({}){} RETURNING {}{}",
                postrust_sql::escape_ident(schema_name),
                postrust_sql::escape_ident(table_name),
                qualified_table,
                names
                    .iter()
                    .map(|c| postrust_sql::escape_ident(c))
                    .collect::<Vec<_>>()
                    .join(", "),
                placeholders.join(", "),
                conflict_sql,
                written_row_json(
                    context.names,
                    schema_name,
                    table_name,
                    &qualified_table,
                    &column_types
                ),
                check_sql
            );
            trace!("Executing INSERT SQL: {}", sql);
            let written: Vec<serde_json::Value> = names
                .iter()
                .filter_map(|column| {
                    let value = columns.get(*column)?;
                    Some(write_operand(&column_types, column, value))
                })
                .collect();
            statement(
                sql,
                written.iter().chain(&conflict_values).chain(&check_values),
            )
            .fetch_optional(&mut *conn)
            .await
            // A constraint the write violated is reported against the rows
            // the statement was given, which is where Hasura reports it.
            .map_err(|error| at_path(database_error(error), &context.objects))?
        };

        // `DO NOTHING` writes nothing and returns nothing, which is the answer
        // rather than an error: the row that was already there stays.
        let Some(written) = written else {
            return Ok(serde_json::Value::Null);
        };
        refuse_unchecked_rows(std::slice::from_ref(&written), !check_sql.is_empty())
            .map_err(|error| at_path(error, &context.objects))?;
        let row: serde_json::Value = written.try_get(0).unwrap_or(serde_json::Value::Null);
        *written_count += 1;

        // Then the rows that point at this one, which need its key.
        for (relationship, data, conflict) in to_many {
            let plan =
                postrust_core::embed::EmbedPlan::resolve(&relationship.relationship, context.cache)
                    .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            let children = match data {
                serde_json::Value::Array(items) => items,
                serde_json::Value::Object(map) => vec![serde_json::Value::Object(map)],
                serde_json::Value::Null => Vec::new(),
                _ => {
                    return Err(async_graphql::Error::new(format!(
                        "\"{}\" takes objects to insert",
                        relationship.name
                    )))
                }
            };
            for (child_index, child) in children.into_iter().enumerate() {
                let serde_json::Value::Object(mut child) = child else {
                    continue;
                };
                for (local, foreign) in &plan.columns {
                    // The parent's key is what makes the child a child, so a
                    // child that writes it too is asking for a different
                    // parent than the one it is nested inside.
                    if child.get(foreign).is_some_and(|v| !v.is_null()) {
                        return Err(at_path(
                            validation_error(format!(
                                "cannot insert \"{}\" columns as their values are already \
                                 being determined by parent insert",
                                foreign
                            )),
                            &format!(
                                "{}.{}{}",
                                context.row,
                                relationship.name,
                                match relationship.is_list {
                                    true => format!(".data[{}]", child_index),
                                    false => ".data".to_string(),
                                }
                            ),
                        ));
                    }
                    if let Some(value) = row.get(local) {
                        child.insert(foreign.clone(), value.clone());
                    }
                }
                // `...objects[0].articles.data[0]`, which is the path
                // Hasura answers for a child that writes its parent's key.
                // One row written after its parent -- a mapped object
                // relationship with `after_parent` -- has no index: there is
                // no list for it to be an item of.
                let at = match relationship.is_list {
                    true => format!(".data[{}]", child_index),
                    false => ".data".to_string(),
                };
                let under = format!("{}.{}", context.row, relationship.name);
                let nested = InsertContext {
                    on_conflict: conflict.clone(),
                    cache: context.cache,
                    relationships: context.relationships,
                    type_names: context.type_names,
                    names: context.names,
                    caller: context.caller,
                    row: format!("{}{}", under, at),
                    objects: format!("{}.data", under),
                    conflict: format!("{}.on_conflict", under),
                };
                insert_row(
                    conn,
                    &plan.foreign_schema,
                    &plan.foreign_table,
                    child,
                    &nested,
                    written_count,
                )
                .await?;
            }
        }

        Ok(row)
    })
}

/// What a nested insert needs to follow a relationship.
///
/// Cloned per row and per nested row, which costs three strings: the paths are
/// the only part that differs between them, and the rest is references and a
/// `Caller`.
#[derive(Clone)]
struct InsertContext<'a> {
    /// What to do when this row conflicts. A nested row carries its own, from
    /// the `on_conflict` beside its `data`.
    on_conflict: Option<serde_json::Value>,
    cache: &'a SchemaCache,
    relationships: &'a HashMap<String, Vec<RelationshipField>>,
    /// (schema, table) -> the GraphQL type name, which keys the relationship
    /// map. A table's type is not always its name: a second schema prefixes
    /// it, and a name may have been given.
    type_names: &'a HashMap<(String, String), String>,
    /// The names columns are exposed under, so a written value keyed by a
    /// field reaches the column it names.
    names: &'a crate::names::NameOverrides,
    /// Who is writing, so that a permission's presets and its check reach
    /// every row this insert writes -- including the nested ones, which are
    /// rows of other tables under other rules.
    caller: crate::role::Caller<'a>,
    /// Where this row is in the request, as Hasura writes such a place:
    /// `$.selectionSet.insert_author.args.objects[0]`, and one level down
    /// `$.selectionSet.insert_author.args.objects[0].articles.data[0]`. A
    /// column of it is that with the field's name appended.
    row: String,
    /// Where the rows this statement writes were named. What a refused `check`
    /// is reported against -- the argument, not the row inside it, which is
    /// what Hasura answers.
    objects: String,
    /// Where this statement's `on_conflict` was named.
    conflict: String,
}

/// Written rows under the names their columns are exposed by, for those that
/// cannot be read again under them.
fn exposed_rows(
    rows: Vec<Value>,
    table: &postrust_core::schema_cache::Table,
    names: &crate::names::NameOverrides,
) -> Vec<Value> {
    if !names.renames_columns(&table.schema, &table.name) {
        return rows;
    }
    rows.into_iter()
        .map(|row| match row {
            Value::Object(columns) => Value::Object(
                columns
                    .into_iter()
                    .map(|(column, value)| {
                        let exposed = names
                            .column(&table.schema, &table.name, &column)
                            .map(async_graphql::Name::new);
                        (exposed.unwrap_or(column), value)
                    })
                    .collect(),
            ),
            other => other,
        })
        .collect()
}

/// Re-read written rows so that a mutation's `returning` can carry
/// relationships and computed fields.
///
/// `RETURNING row_to_json(t.*)` gives the table's own columns and nothing
/// else, so a relationship asked for beside them had no value to resolve --
/// and a non-null list field with no value is an error, which meant a mutation
/// that had written its rows correctly answered as though it had failed. The
/// write is not in doubt; only the shape of the answer is.
///
/// So the rows are read again by their primary key, through the same
/// projection an ordinary query uses. One extra round trip, and only when the
/// selection actually asks for something `RETURNING` cannot give.
#[allow(clippy::too_many_arguments)]
async fn reread_returning(
    pool: &PgPool,
    gql_ctx: &GraphQLContext,
    schema_name: &str,
    table_name: &str,
    type_name: &str,
    rows: Vec<Value>,
    returning: async_graphql::SelectionField<'_>,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    names: &crate::names::NameOverrides,
    max_rows: Option<i64>,
) -> Result<Vec<Value>, async_graphql::Error> {
    let guard = gql_ctx
        .schema_cache
        .get()
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    let Some(cache) = guard.as_ref() else {
        return Ok(rows);
    };
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    let Some(table) = cache.get_table(&qi) else {
        return Ok(rows);
    };
    if table.pk_cols.is_empty()
        || names
            .listed_columns(schema_name, table_name)
            .is_some_and(|listed| !table.pk_cols.iter().all(|key| listed.contains(key)))
    {
        // Nothing to identify the rows by, or nothing this role may: the key
        // is in neither what came back nor what it could look for. The
        // columns are still right, once they are called what they are exposed
        // as.
        return Ok(exposed_rows(rows, table, names));
    }

    let mut param_idx = 1usize;
    let mut values: Vec<serde_json::Value> = Vec::new();
    let mut alias_counter = 0usize;
    let embeds = build_embed_expressions(
        &gql_ctx.caller(),
        cache,
        relationships,
        type_name,
        "src",
        returning.selection_set(),
        max_rows,
        &mut alias_counter,
        &mut param_idx,
        &mut values,
        names,
    )?;
    let computed = computed_projections(
        table,
        returning.selection_set(),
        "src",
        names,
        cache,
        &mut param_idx,
        &mut values,
    )?;
    // A rename is reason enough to read the rows again: `RETURNING` answers in
    // the table's own column names, which are not the names the client asked
    // under.
    let renames = names.renames_columns(&table.schema, &table.name);
    if embeds.is_empty() && computed.is_empty() && !renames {
        return Ok(rows);
    }

    // One row per key written, in the order they were written.
    let mut conditions = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut parts = Vec::with_capacity(table.pk_cols.len());
        for column in &table.pk_cols {
            let Value::Object(map) = row else {
                return Ok(rows);
            };
            let Some(value) = map.get(&async_graphql::Name::new(column)) else {
                return Ok(rows);
            };
            // Cast to the key's own type: a `uuid` key comes back as text,
            // and `uuid = text` is not a comparison PostgreSQL has -- the
            // write failed, and was rolled back, for wanting its own row.
            // Only a key that came back as text, as a comparison is cast
            // anywhere else here.
            let cast = match table.columns.get(column) {
                Some(key) if value_to_json(value).is_string() => {
                    format!("::{}", key.nominal_type)
                }
                _ => String::new(),
            };
            parts.push(format!(
                "{} = ${}{}",
                postrust_sql::escape_ident(column),
                param_idx,
                cast
            ));
            values.push(value_to_json(value));
            param_idx += 1;
        }
        conditions.push(format!("({})", parts.join(" AND ")));
    }
    if conditions.is_empty() {
        return Ok(rows);
    }

    let mut projection =
        rename_projection(table, "src", names).unwrap_or_else(|| "src.*".to_string());
    for expression in &computed {
        projection.push_str(", ");
        projection.push_str(expression);
    }
    for (name, expression) in &embeds {
        projection.push_str(", ");
        projection.push_str(expression);
        projection.push_str(" AS ");
        projection.push_str(&postrust_sql::escape_ident(name));
    }

    let sql = format!(
        "SELECT {} FROM (SELECT {} FROM (SELECT {} FROM {}.{} WHERE {}) AS src) AS pgrst_r",
        row_json("pgrst_r", &exposed_column_types(table, names)),
        projection,
        names.row_columns(schema_name, table_name, None),
        postrust_sql::escape_ident(schema_name),
        postrust_sql::escape_ident(table_name),
        conditions.join(" OR ")
    );

    // The same transaction the write went into: the rows it is reading are the
    // rows that write produced, and nothing has committed yet.
    let mut guard = write_tx(gql_ctx, pool).await?;
    let conn = guard.as_mut().expect("write_tx opens one");
    let reread = execute_query_on(conn, &sql, &values).await?;
    drop(guard);

    if reread.is_empty() {
        return Ok(rows);
    }
    Ok(reread.into_iter().map(json_to_value).collect())
}

/// Execute an insert mutation.
async fn execute_insert(
    pool: &PgPool,
    gql_ctx: &GraphQLContext,
    schema_name: &str,
    table_name: &str,
    objects: serde_json::Value,
    context: &InsertContext<'_>,
    // Whether the client wrote one row rather than a list of them. Only the
    // error paths care: `insert_x_one(object: {...})` has no row to index, so
    // its rows are named `args.object` and not `args.object[0]`.
    single: bool,
) -> Result<(Vec<Value>, usize), async_graphql::Error> {
    trace!("Insert mutation for {}: {:?}", table_name, objects);

    // Handle both array and single object
    let objects_array = match objects {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::Object(obj) => vec![serde_json::Value::Object(obj)],
        _ => {
            return Err(async_graphql::Error::new(
                "objects must be an array or object",
            ))
        }
    };

    // `insert_x(objects: [])` writes nothing and says so. A client that
    // builds the list from what it has to save sends an empty one when it has
    // nothing, and Hasura answers `affected_rows: 0` rather than an error.
    if objects_array.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let mut guard = write_tx(gql_ctx, pool).await?;
    let conn = guard.as_mut().expect("write_tx opens one");

    let mut inserted: Vec<Value> = Vec::new();
    let mut written = 0usize;

    for (index, object) in objects_array.into_iter().enumerate() {
        let serde_json::Value::Object(map) = object else {
            return Err(async_graphql::Error::new(
                "each object to insert is an object",
            ));
        };
        // This row's own place in the request, which is what an error inside
        // it is reported against.
        let context = InsertContext {
            row: match single {
                true => context.objects.clone(),
                false => format!("{}[{}]", context.objects, index),
            },
            ..context.clone()
        };
        let row = insert_row(conn, schema_name, table_name, map, &context, &mut written).await?;
        // A row `DO NOTHING` left alone is not in `returning` and is not in
        // `affected_rows` either: nothing was written, and the row that was
        // already there is not this mutation's to report.
        if !row.is_null() {
            inserted.push(json_to_value(row));
        }
    }

    Ok((inserted, written))
}

/// Shape a mutation's result for the field that asked for it.
///
/// A by-key mutation answers with the row, or with null where the key matched
/// nothing. Every other mutation answers with the table's mutation response,
/// which carries `affected_rows` alongside the rows themselves -- a client may
/// ask for no rows back and still need the count, which is the usual case for
/// a delete.
///
/// The count is passed in rather than taken from the rows, because a nested
/// insert writes more rows than it returns: two articles each carrying a new
/// author is four rows written and two returned, and four is the answer.
fn mutation_result<'a>(rows: Vec<Value>, affected: usize, by_key: bool) -> Option<FieldValue<'a>> {
    if by_key {
        return rows.into_iter().next().map(FieldValue::value);
    }
    let mut response = async_graphql::indexmap::IndexMap::new();
    response.insert(
        async_graphql::Name::new("affected_rows"),
        Value::from(affected),
    );
    response.insert(async_graphql::Name::new("returning"), Value::List(rows));
    Some(FieldValue::value(Value::Object(response)))
}

/// Bind a JSON value to a sqlx query.
///
/// Every value a GraphQL request carries reaches the database through here, as
/// a bound parameter, and that is what makes the `AssertSqlSafe` around each
/// statement in this module true rather than hopeful. sqlx 0.9 takes only a
/// `&'static str` as SQL unless told otherwise, and the statements here are
/// built at runtime because their shape follows the request -- which columns,
/// which tables, how many rows. What is spliced in comes from the schema cache
/// or from this module, never from the request: identifiers, each quoted with
/// `postrust_sql::escape_ident` first, the catalog's type names, and SQL
/// written here.
/// `sql` with `values` bound, each as the type its JSON has.
///
/// sqlx keeps each statement it prepares, on the connection, under its text
/// alone, and a prepared statement has the parameter types it was prepared
/// with. `total: 5` and then `total: 5.5` are the same text with an `int8`
/// and then a `float8` behind the same `$1`; the second was sent to the
/// statement prepared for the first, and PostgreSQL read its bytes as the
/// other type: 5.5 stored as 4617878467915022336. So the text says which
/// types it was prepared with, where they are not all text, and a statement
/// is only ever sent the types it has.
fn statement<'v>(
    sql: impl AsRef<str>,
    values: impl IntoIterator<Item = &'v serde_json::Value>,
) -> sqlx::query::Query<'static, sqlx::Postgres, sqlx::postgres::PgArguments> {
    let values: Vec<&serde_json::Value> = values.into_iter().collect();
    let types: String = values.iter().map(|value| bound_as(value)).collect();
    let sql = sql.as_ref();
    let mut query = match types.chars().any(|ty| ty != 't') {
        true => sqlx::query(AssertSqlSafe(format!("{sql}\n/* {types} */"))),
        false => sqlx::query(AssertSqlSafe(sql.to_string())),
    };
    for value in values {
        query = bind_json_value(query, value);
    }
    query
}

/// The type [`bind_json_value`] binds a value as, as one letter. The two
/// change together.
fn bound_as(value: &serde_json::Value) -> char {
    match value {
        serde_json::Value::Bool(_) => 'b',
        serde_json::Value::Number(n) if n.as_i64().is_some() => 'i',
        serde_json::Value::Number(n) => match exact_number(n) {
            Some(exact) if exact == 0 => 'f',
            Some(_) => 'n',
            None => 't',
        },
        // A null is an absent string, and everything else is written out.
        _ => 't',
    }
}

/// A number that is no `int8`, as a `numeric` with every digit it was given.
///
/// Never as a double. PostgreSQL compares a `numeric` column with a double by
/// making a double of the column, so `{_eq: 20000000000000000002}` was true of
/// every amount near it, and an update or a delete meant for one row reached
/// them all. A `numeric` parameter is exact, and beside a `float8` column
/// PostgreSQL makes of it the double that was written.
///
/// None for one with more digits or a larger exponent than is worth expanding
/// here. That is sent as text, which is exact as well: see [`sent_as_text`].
fn exact_number(number: &serde_json::Number) -> Option<sqlx::types::BigDecimal> {
    /// Beyond any double, and far within what a `numeric` holds.
    const LONGEST: usize = 1000;

    let text = number.to_string();
    let exponent = match text.split_once(['e', 'E']) {
        Some((_, exponent)) => exponent.parse::<i32>().ok()?,
        None => 0,
    };
    if text.len() > LONGEST || exponent.unsigned_abs() as usize > LONGEST {
        return None;
    }
    text.parse().ok()
}

/// Whether a scalar reaches PostgreSQL as text, and so has to be told what it
/// is compared with.
fn sent_as_text(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null | serde_json::Value::String(_) => true,
        serde_json::Value::Number(_) => bound_as(value) == 't',
        _ => false,
    }
}

fn bind_json_value<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    value: &serde_json::Value,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match value {
        serde_json::Value::Null => query.bind(None::<String>),
        serde_json::Value::Bool(b) => query.bind(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                query.bind(i)
            } else {
                match exact_number(n) {
                    // A zero is exact as a double too, and keeps its sign.
                    Some(exact) if exact == 0 => query.bind(n.as_f64().unwrap_or_default()),
                    Some(exact) => query.bind(exact),
                    None => query.bind(n.to_string()),
                }
            }
        }
        serde_json::Value::String(s) => query.bind(s.clone()),
        _ => query.bind(value.to_string()),
    }
}

/// Execute an update mutation.
#[allow(clippy::too_many_arguments)] // the predicate needs the schema it reads
async fn execute_update(
    pool: &PgPool,
    gql_ctx: &GraphQLContext,
    schema_name: &str,
    table_name: &str,
    type_name: &str,
    operators: Vec<(&'static str, serde_json::Value)>,
    column_types: HashMap<String, String>,
    where_clause: Option<serde_json::Value>,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    names: &crate::names::NameOverrides,
) -> Result<Vec<Value>, async_graphql::Error> {
    use sqlx::Row;

    trace!("Update mutation for {}: {:?}", table_name, operators);

    // Build the SET clause. Each operator writes a column in terms of itself
    // except `_set`, which replaces it -- `_inc` adds, the jsonb operators
    // concatenate or remove, and a client may send several in one mutation as
    // long as they name different columns.
    let mut set_parts: Vec<String> = Vec::new();
    let mut set_values: Vec<serde_json::Value> = Vec::new();
    let mut param_idx = 1;
    let mut written: HashSet<String> = HashSet::new();

    // What the permission writes whatever the request said. A preset overrides
    // rather than collides -- one a client could override is not a preset --
    // so these go in first and the operators below step around the columns
    // they name.
    //
    // This is also what makes an update with no `_set` at all a real update:
    // `update_resident(where: {...})` under a permission whose `set` names
    // `city` changes `city`, and answers with the rows it changed rather than
    // with nothing.
    let preset = crate::role::presets(
        &gql_ctx.caller(),
        names,
        schema_name,
        table_name,
        crate::role::Verb::Update,
    )
    .map_err(|fault| refused(&fault, crate::role::Verb::Update))?;
    let preset_columns: HashSet<&str> = preset.iter().map(|(name, _)| name.as_str()).collect();
    for (column, value) in &preset {
        let placeholder =
            write_expression(&column_types, column, value, &format!("${}", param_idx));
        set_parts.push(format!(
            "{} = {}",
            postrust_sql::escape_ident(column),
            placeholder
        ));
        set_values.push(write_operand(&column_types, column, value));
        param_idx += 1;
    }

    for (operator, payload) in &operators {
        let serde_json::Value::Object(map) = payload else {
            return Err(async_graphql::Error::new(format!(
                "\"{}\" takes an object mapping columns to values",
                operator
            )));
        };
        for (field, value) in map {
            let column = &names
                .column_source(schema_name, table_name, field)
                .unwrap_or(field)
                .to_string();
            // A preset has this column. Not the duplicate-write error below:
            // the request is allowed to name it, and the permission wins.
            if preset_columns.contains(column.as_str()) {
                continue;
            }
            if !written.insert(column.clone()) {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" is written twice in one update; a column may be \
                     changed by one operator at a time",
                    column
                )));
            }
            if *operator == "_set" && value.is_null() {
                let found =
                    column_without_null(&gql_ctx.schema_cache, schema_name, table_name, column);
                if let Some(found) = found.await {
                    return Err(null_refused(&found, "$"));
                }
            }
            let quoted = postrust_sql::escape_ident(column);
            // `_set` writes the column and `_inc` adds to it, so both take a
            // value of the column's type and are cast to it -- `money + $1`
            // is not an operator PostgreSQL has, and neither is `money +
            // double precision`, which is what a bound number arrives as. The
            // others already say what they need -- `::jsonb` for a
            // concatenation, `::text[]` for a path -- and casting twice would
            // be wrong for `_delete_elem`, whose operand is an integer rather
            // than a value of the column.
            let placeholder = match *operator {
                "_set" | "_inc" => {
                    write_expression(&column_types, column, value, &format!("${}", param_idx))
                }
                _ => format!("${}", param_idx),
            };
            // The assignment PostgreSQL needs, which for everything but `_set`
            // reads the column's current value.
            let assignment = match *operator {
                "_set" => format!("{} = {}", quoted, placeholder),
                "_inc" => format!("{} = {} + {}", quoted, quoted, placeholder),
                "_append" => format!("{} = {} || {}::jsonb", quoted, quoted, placeholder),
                "_prepend" => format!("{} = {}::jsonb || {}", quoted, placeholder, quoted),
                "_delete_key" => format!("{} = {} - {}::text", quoted, quoted, placeholder),
                "_delete_elem" => format!("{} = {} - {}::int", quoted, quoted, placeholder),
                // A path is a list of keys, and one parameter carrying
                // `["name","last"]` is a JSON array -- which PostgreSQL reads
                // as an array literal and refuses, `malformed array literal`.
                // The elements are bound one at a time into an `ARRAY[...]`,
                // the same way the key-existence comparisons take theirs.
                "_delete_at_path" => {
                    let Some(steps) = value.as_array() else {
                        return Err(async_graphql::Error::new(format!(
                            "\"_delete_at_path\" on \"{}\" takes a list of keys",
                            column
                        )));
                    };
                    let path = sql_array(steps, "text[]", &mut param_idx, &mut set_values);
                    set_parts.push(format!("{} = {} #- {}", quoted, quoted, path));
                    continue;
                }
                other => {
                    return Err(async_graphql::Error::new(format!(
                        "unsupported update operator \"{}\"",
                        other
                    )))
                }
            };
            if *operator == "_set"
                && matches!(
                    column_types.get(column).map(String::as_str),
                    Some("geometry") | Some("geography")
                )
            {
                check_geojson(value)?;
            }
            set_parts.push(assignment);
            set_values.push(match *operator {
                "_set" => write_operand(&column_types, column, value),
                _ => value.clone(),
            });
            param_idx += 1;
        }
    }

    // An update that changes nothing changes no rows. Refusing it looks like
    // the stricter answer and is the wrong one: a client building `_set` from
    // a form the user submitted unchanged sends an empty object, and the
    // honest report of what happened is that nothing did.
    if set_parts.is_empty() {
        return Ok(Vec::new());
    }

    // Build WHERE clause. It can follow a relationship, the same way a query's
    // can: `update_article(where: {author: {name: {_eq: "x"}}})` names the
    // rows by something they point at rather than by a column of their own.
    let guard = gql_ctx
        .schema_cache
        .get()
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    let cache = guard
        .as_ref()
        .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
    //
    // As the caller, so that a relationship it follows reaches only the rows
    // the caller may read: which rows an update matched is an answer about
    // the rows it was matched through.
    let scope = WhereScope::table(schema_name, table_name, type_name, names)
        .under_alias(WRITTEN_ROW)
        .with_resolution(cache, relationships)
        .for_caller(gql_ctx.caller());
    let (where_sql, where_values) = build_where_clause(where_clause.as_ref(), param_idx, &scope)?;

    // An absent or unrecognised `where` argument yields an empty clause, which
    // would update every row in the table. Refuse instead.
    if where_sql.is_empty() {
        return Err(async_graphql::Error::new(format!(
            "update on \"{}\" requires a `where` argument with at least one \
             recognised condition; refusing to update every row",
            table_name
        )));
    }

    // What the changed row has to satisfy for the change to stand. Evaluated
    // in the `RETURNING` clause, against the row as written -- which is the
    // only place it can honestly be evaluated, and costs neither a re-read nor
    // a way to identify the rows afterwards.
    let (check_sql, check_values) = permission_check_sql(
        gql_ctx,
        names,
        schema_name,
        table_name,
        crate::role::Verb::Update,
        // The server's own predicate, so not evaluated as the caller.
        &scope.as_system(),
        param_idx + where_values.len(),
    )?;

    let sql = format!(
        "UPDATE {}.{} AS {} SET {} {} RETURNING {}{}",
        postrust_sql::escape_ident(schema_name),
        postrust_sql::escape_ident(table_name),
        postrust_sql::escape_ident(WRITTEN_ROW),
        set_parts.join(", "),
        where_sql,
        written_row_json(
            names,
            schema_name,
            table_name,
            &postrust_sql::escape_ident(WRITTEN_ROW),
            &column_types
        ),
        check_sql
    );

    trace!("Executing UPDATE SQL: {}", sql);

    // What is set, then what narrows it, and the check's last, because
    // `RETURNING` is.
    let query = statement(
        sql,
        set_values.iter().chain(&where_values).chain(&check_values),
    );

    let mut guard = write_tx(gql_ctx, pool).await?;
    let conn = guard.as_mut().expect("write_tx opens one");
    let rows = query.fetch_all(&mut **conn).await.map_err(database_error)?;

    refuse_unchecked_rows(&rows, !check_sql.is_empty())?;

    let updated: Vec<Value> = rows
        .iter()
        .filter_map(|row| row.try_get::<serde_json::Value, _>(0).ok())
        .map(json_to_value)
        .collect();

    Ok(updated)
}

/// A permission's check, as a column of the write's `RETURNING`.
///
/// Empty where nothing has to be checked. Otherwise `, (<predicate>) AS ...`,
/// evaluated per written row against the row itself -- so a row the permission
/// refuses is known before the transaction is settled, and settling it is
/// already a rollback once an error is reported.
fn permission_check_sql(
    gql_ctx: &GraphQLContext,
    names: &crate::names::NameOverrides,
    schema_name: &str,
    table_name: &str,
    verb: crate::role::Verb,
    scope: &WhereScope<'_>,
    start_param_idx: usize,
) -> Result<(String, Vec<serde_json::Value>), async_graphql::Error> {
    let check = crate::role::write_check(&gql_ctx.caller(), names, schema_name, table_name, verb)
        .map_err(|fault| refused(&fault, verb))?;
    let Some(check) = check else {
        return Ok((String::new(), Vec::new()));
    };

    let mut values = Vec::new();
    let mut param_idx = start_param_idx;
    let mut alias_counter = 0usize;
    let condition = build_condition(
        &check,
        scope,
        &mut param_idx,
        &mut values,
        &mut alias_counter,
    )?;
    Ok(match condition {
        // A check that compiles to nothing restricts nothing, which is what an
        // empty one says.
        None => (String::new(), Vec::new()),
        Some(sql) => (
            format!(
                ", ({}) AS {}",
                sql,
                postrust_sql::escape_ident(CHECK_COLUMN)
            ),
            values,
        ),
    })
}

/// The column a permission's check is returned in.
const CHECK_COLUMN: &str = "pgrst_permission_check";

/// The transaction-local setting an upsert leaves its mark in when it
/// overwrites a row, so that `RETURNING` can tell which check applies.
const OVERWRITE_SETTING: &str = "pgrst.upsert_overwrote";

/// The next mark. One per statement, so that a row one upsert overwrote does
/// not make the next upsert of the same transaction look like an overwrite.
static OVERWRITE_MARK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Refuse the whole write if any row it produced fails the permission's check.
///
/// Every row, not the first: a mutation is one transaction and a single
/// refused row takes the rest with it, which is what makes a check a rule
/// about the write rather than about a row. A null counts as a failure -- an
/// unknown is not a satisfied condition.
fn refuse_unchecked_rows(
    rows: &[sqlx::postgres::PgRow],
    checked: bool,
) -> Result<(), async_graphql::Error> {
    if !checked {
        return Ok(());
    }
    use sqlx::Row;
    let all_passed = rows
        .iter()
        .all(|row| row.try_get::<bool, _>(CHECK_COLUMN).unwrap_or(false));
    match all_passed {
        true => Ok(()),
        false => Err(coded_error("permission-error", crate::role::CHECK_FAILED)),
    }
}

/// Execute a delete mutation.
#[allow(clippy::too_many_arguments)] // the projection needs the schema it reads
async fn execute_delete(
    pool: &PgPool,
    gql_ctx: &GraphQLContext,
    schema_name: &str,
    table_name: &str,
    type_name: &str,
    where_clause: Option<serde_json::Value>,
    returning: Option<async_graphql::SelectionField<'_>>,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    names: &crate::names::NameOverrides,
    max_rows: Option<i64>,
) -> Result<Vec<Value>, async_graphql::Error> {
    use sqlx::Row;

    trace!("Delete mutation for {}", table_name);

    let guard = gql_ctx
        .schema_cache
        .get()
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    let cache = guard
        .as_ref()
        .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    let column_types = cache
        .get_table(&qi)
        .map(|table| exposed_column_types(table, names))
        .unwrap_or_default();

    // Build WHERE clause. It can follow a relationship -- `delete_article(where:
    // {author: {id: {_eq: 2}}})` is the article-by-author delete anyone writes
    // -- so the scope is given the schema to resolve one with, and the caller
    // whose permissions decide which related rows it may be matched through.
    let scope = WhereScope::table(schema_name, table_name, type_name, names)
        .under_alias(WRITTEN_ROW)
        .with_resolution(cache, relationships)
        .for_caller(gql_ctx.caller());
    let (where_sql, values) = build_where_clause(where_clause.as_ref(), 1, &scope)?;

    // An absent or unrecognised `where` argument yields an empty clause, which
    // would delete every row in the table. Refuse instead.
    if where_sql.is_empty() {
        return Err(async_graphql::Error::new(format!(
            "delete on \"{}\" requires a `where` argument with at least one \
             recognised condition; refusing to delete every row",
            table_name
        )));
    }

    // A relationship or computed field asked for in `returning` cannot be read
    // from the table afterwards -- the rows are gone by then. Nor may it be
    // read in the statement that deletes them, which is what this did: one
    // statement sees the database as it was before it ran, so the rows the
    // delete cascaded to were still listed under the row that took them with
    // it. So the delete answers its rows first, and what hangs off them is
    // then read with those rows as the table, in the same transaction: what
    // is gone is gone, and what a trigger changed has changed. It is what an
    // update's `returning` shows too, read again after the write.
    let mut projection = String::new();
    let mut read_values: Vec<serde_json::Value> = Vec::new();
    let renamed = cache
        .get_table(&qi)
        .and_then(|table| rename_projection(table, "src", names));
    if let Some(returning) = returning {
        let mut param_idx = 1usize;
        let mut alias_counter = 0usize;
        let embeds = build_embed_expressions(
            &gql_ctx.caller(),
            cache,
            relationships,
            type_name,
            "src",
            returning.selection_set(),
            max_rows,
            &mut alias_counter,
            &mut param_idx,
            &mut read_values,
            names,
        )?;
        let computed = match cache.get_table(&qi) {
            Some(table) => computed_projections(
                table,
                returning.selection_set(),
                "src",
                names,
                cache,
                &mut param_idx,
                &mut read_values,
            )?,
            None => Vec::new(),
        };
        for expression in &computed {
            projection.push_str(", ");
            projection.push_str(expression);
        }
        for (name, expression) in &embeds {
            projection.push_str(", ");
            projection.push_str(expression);
            projection.push_str(" AS ");
            projection.push_str(&postrust_sql::escape_ident(name));
        }
    }

    let written = postrust_sql::escape_ident(WRITTEN_ROW);
    let table_sql = format!(
        "{}.{}",
        postrust_sql::escape_ident(schema_name),
        postrust_sql::escape_ident(table_name)
    );
    let mut guard = write_tx(gql_ctx, pool).await?;
    let conn = guard.as_mut().expect("write_tx opens one");

    if projection.is_empty() {
        let sql = match &renamed {
            None => format!(
                "DELETE FROM {} AS {} {} RETURNING {}",
                table_sql,
                written,
                where_sql,
                written_row_json(names, schema_name, table_name, &written, &column_types)
            ),
            Some(renamed) => format!(
                "WITH pgrst_deleted AS (DELETE FROM {} AS {} {} RETURNING {}) \
                 SELECT {} FROM (SELECT {} FROM pgrst_deleted AS src) AS pgrst_r",
                table_sql,
                written,
                where_sql,
                names.row_columns(schema_name, table_name, Some(WRITTEN_ROW)),
                row_json("pgrst_r", &column_types),
                renamed
            ),
        };
        trace!("Executing DELETE SQL: {}", sql);
        let rows = statement(sql, &values)
            .fetch_all(&mut **conn)
            .await
            .map_err(database_error)?;
        return Ok(rows
            .iter()
            .filter_map(|row| row.try_get::<serde_json::Value, _>(0).ok())
            .map(json_to_value)
            .collect());
    }

    // The rows as one document, in the order they were deleted.
    let sql = format!(
        "WITH pgrst_deleted AS (DELETE FROM {} AS {} {} RETURNING {}) \
         SELECT coalesce(json_agg(row_to_json(pgrst_deleted)), '[]'::json) FROM pgrst_deleted",
        table_sql,
        written,
        where_sql,
        names.row_columns(schema_name, table_name, Some(WRITTEN_ROW)),
    );
    trace!("Executing DELETE SQL: {}", sql);
    let gone = statement(sql, &values)
        .fetch_one(&mut **conn)
        .await
        .map_err(database_error)?
        .try_get::<serde_json::Value, _>(0)
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    if gone.as_array().is_none_or(|rows| rows.is_empty()) {
        return Ok(Vec::new());
    }

    // And read as the table they were rows of: a column the document does not
    // have -- one this role may not read -- is null and is not selected.
    read_values.push(gone);
    let sql = format!(
        "SELECT {} FROM (SELECT {}{} FROM (SELECT {} FROM \
         json_populate_recordset(NULL::{}, ${}::json)) AS src) AS pgrst_r",
        row_json("pgrst_r", &column_types),
        renamed.unwrap_or_else(|| "src.*".to_string()),
        projection,
        names.row_columns(schema_name, table_name, None),
        table_sql,
        read_values.len(),
    );
    trace!("Reading what was deleted: {}", sql);
    let deleted = execute_query_on(conn, &sql, &read_values).await?;
    drop(guard);

    Ok(deleted.into_iter().map(json_to_value).collect())
}

/// The predicate a role's permission adds to every read of one table.
///
/// `None` where nothing restricts the read: no permission document, an
/// administrator, or a permission whose filter is `{}`. The value is a
/// `<table>_bool_exp` like any other, because [`crate::role::permission_where`]
/// rewrites it into one -- which is what lets the same compiler serve both and
/// keeps a permission able to say everything a `where` can.
fn permission_predicate(
    caller: &crate::role::Caller<'_>,
    names: &crate::names::NameOverrides,
    schema: &str,
    table: &str,
) -> Result<Option<serde_json::Value>, async_graphql::Error> {
    permission_filter(caller, names, schema, table, crate::role::Verb::Select)
}

/// The same, for whichever grant the operation is asking under.
fn permission_filter(
    caller: &crate::role::Caller<'_>,
    names: &crate::names::NameOverrides,
    schema: &str,
    table: &str,
    verb: crate::role::Verb,
) -> Result<Option<serde_json::Value>, async_graphql::Error> {
    crate::role::row_filter(caller, names, schema, table, verb)
        .map(|filter| filter.map(|predicate| serde_json::json!({ PERMISSION: predicate })))
        .map_err(|fault| refused(&fault, verb))
}

/// The key a permission's own predicate is wrapped in on its way to the
/// compiler.
///
/// The two halves of a `where` are the same language and are compiled by the
/// same code, which is what keeps a permission able to say everything a client
/// can. They are not evaluated by the same party: a client's half asks what
/// *this caller* may see, and a permission's half is the server's own
/// predicate, evaluated as the server.
///
/// The difference shows on a relationship. `{"Artist": {"id":
/// "X-Hasura-Artist-Id"}}` on `Track` grants the tracks belonging to the
/// caller's artist -- to a role that has no permission on `Artist` at all, and
/// is not meant to have one: the predicate consults that table, it does not
/// expose it. Compiled as the caller, it needs a permission that does not
/// exist and refuses itself; compiled as the server, it says what it was
/// written to say. `_exists` has always worked this way and says so where it
/// is built; this is the same rule for the relationship a permission follows.
///
/// The name cannot collide with a column: no boolean expression a client can
/// write has this field, because no input type declares it.
const PERMISSION: &str = "_permission";

/// How many rows a permission lets one read return.
///
/// A ceiling rather than a default: a request asking for more gets this, one
/// asking for fewer gets what it asked for, and one asking for nothing gets
/// the ceiling. The same rule `PGRST_MAX_ROWS` follows, folded with it.
fn permission_limit(
    caller: &crate::role::Caller<'_>,
    names: &crate::names::NameOverrides,
    schema: &str,
    table: &str,
) -> Option<i64> {
    crate::role::read_limit(caller, names, schema, table)
}

/// Both predicates, as one.
///
/// Written as an `_and` rather than as two clauses so that everything
/// downstream -- parameter numbering, relationship resolution, the `EXISTS`
/// that a relationship predicate becomes -- happens once, in one place, for
/// both halves.
///
/// And where the request's half is checked for what only a request can get
/// wrong: see [`no_null_compared`]. Here because this is the last place the
/// two are apart -- a permission is written by whoever runs the server, and is
/// read as it always was.
fn and_predicates(
    request: Option<serde_json::Value>,
    permission: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, async_graphql::Error> {
    if let Some(request) = &request {
        no_null_compared(request)?;
    }
    Ok(match (request, permission) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only),
        (Some(request), Some(permission)) => {
            Some(serde_json::json!({ "_and": [request, permission] }))
        }
    })
}

/// Refuse a null where a comparison, or what it compares with, belongs.
///
/// `where: {id: {_eq: $id}}` with `$id` never set is a comparison with null,
/// which is true of no row: the query answered nothing and the delete removed
/// nothing, and neither said why. Hasura refuses both -- "unexpected null
/// value" -- and so does this, since a client that forgot a variable is
/// better told than answered. `{title: null}` is the same mistake one level
/// up. `_is_null` is how null is asked about.
///
/// What is walked is a `<table>_bool_exp` as a client wrote it: a column over
/// its comparisons, a relationship over another expression, an aggregate over
/// its predicate. An object with an operator in it is a comparison and
/// anything else is walked into, which reaches all three without knowing
/// which is which.
fn no_null_compared(expression: &serde_json::Value) -> Result<(), async_graphql::Error> {
    let serde_json::Value::Object(fields) = expression else {
        return Ok(());
    };
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("_and" | "_or", serde_json::Value::Array(members)) => {
                members.iter().try_for_each(no_null_compared)?
            }
            ("_and" | "_or" | "_not", _) => no_null_compared(value)?,
            (_, serde_json::Value::Null) => {
                return Err(validation_error(format!(
                    "expected an object for the comparison on \"{}\", but found null",
                    key
                )))
            }
            (_, serde_json::Value::Object(inner)) => {
                let compares = inner
                    .keys()
                    .any(|k| k.starts_with('_') && !matches!(k.as_str(), "_and" | "_or" | "_not"));
                if !compares {
                    no_null_compared(value)?;
                    continue;
                }
                if let Some((operator, _)) = inner.iter().find(|(_, operand)| operand.is_null()) {
                    return Err(validation_error(format!(
                        "unexpected null value for \"{}\" on \"{}\"",
                        operator, key
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Build a WHERE clause from a boolean expression.
///
/// The expression is the JSON form of a `<table>_bool_exp`: column names
/// mapping to comparisons, and `_and`, `_or` and `_not` for structure. It
/// nests, so this recurses.
///
/// Nothing is dropped silently. An operator that is not recognised widens the
/// result set if it is ignored -- every row for a query, every row for a
/// mutation -- so it is an error instead.
fn build_where_clause(
    where_value: Option<&serde_json::Value>,
    start_param_idx: usize,
    scope: &WhereScope<'_>,
) -> Result<(String, Vec<serde_json::Value>), async_graphql::Error> {
    let mut values: Vec<serde_json::Value> = Vec::new();
    let mut param_idx = start_param_idx;
    let mut alias_counter = 0usize;

    let condition = match where_value {
        Some(value) => build_condition(
            value,
            scope,
            &mut param_idx,
            &mut values,
            &mut alias_counter,
        )?,
        None => None,
    };

    Ok(match condition {
        Some(sql) => (format!("WHERE {}", sql), values),
        None => (String::new(), values),
    })
}

/// The table a boolean expression is being read against.
///
/// Column references are qualified with `sql_ref` so that a predicate over a
/// relationship -- which becomes a correlated `EXISTS` against another table --
/// can tell the two apart. Without the qualification a child column sharing a
/// parent column's name would silently resolve to whichever PostgreSQL
/// preferred.
///
/// `resolution` is absent where a caller has no schema cache to hand, which is
/// how the mutation paths are called. A relationship predicate then reports
/// that it cannot be resolved rather than being read as a column.
pub struct WhereScope<'a> {
    /// The table itself, for the comparisons that need a column's type.
    qualified: postrust_core::api_request::QualifiedIdentifier,
    /// How to refer to this table's columns in SQL.
    sql_ref: String,
    /// How to refer to this table's *row*, which is what a function taking the
    /// row is passed. A qualified name reads as a column reference there, so
    /// this is the bare alias.
    row_ref: String,
    /// The GraphQL type name, which is the key into the relationship map.
    type_name: String,
    /// How to refer to the columns of the table the predicate started at, and
    /// which table that is.
    ///
    /// A column comparison written `["$", "name"]` means that table's column,
    /// however many relationships the predicate has descended through since --
    /// which is what makes the form worth having. Equal to this table's own
    /// until an `EXISTS` is entered.
    root_ref: String,
    root_qualified: postrust_core::api_request::QualifiedIdentifier,
    /// The names this table's columns are exposed under, so a predicate
    /// written against a field can be written as SQL against a column.
    names: &'a crate::names::NameOverrides,
    resolution: Option<WhereResolution<'a>>,
    /// Who is asking, so that a predicate following a relationship narrows the
    /// far side to what that caller may read.
    ///
    /// Unrestricted unless a scope is told otherwise, which is what leaves
    /// every path that has no caller to hand -- the mutation ones -- behaving
    /// as it did.
    caller: Option<crate::role::Caller<'a>>,
    /// Whether what is written here is under an odd number of `_not`s, where
    /// matching more rows lets fewer through. See the `_or` of
    /// [`build_condition`].
    negated: bool,
}

/// What a scope needs to follow a relationship.
struct WhereResolution<'a> {
    cache: &'a SchemaCache,
    relationships: &'a HashMap<String, Vec<RelationshipField>>,
}

impl<'a> WhereScope<'a> {
    /// A scope over a table addressed by its qualified name.
    pub fn table(
        schema: &str,
        table: &str,
        type_name: &str,
        names: &'a crate::names::NameOverrides,
    ) -> Self {
        Self {
            qualified: postrust_core::api_request::QualifiedIdentifier::new(schema, table),
            sql_ref: format!(
                "{}.{}",
                postrust_sql::escape_ident(schema),
                postrust_sql::escape_ident(table)
            ),
            row_ref: postrust_sql::escape_ident(table),
            type_name: type_name.to_string(),
            root_ref: format!(
                "{}.{}",
                postrust_sql::escape_ident(schema),
                postrust_sql::escape_ident(table)
            ),
            root_qualified: postrust_core::api_request::QualifiedIdentifier::new(schema, table),
            names,
            resolution: None,
            caller: None,
            negated: false,
        }
    }

    /// The same, referred to by an alias rather than by its name.
    ///
    /// A statement that writes a table has to name that table's row in
    /// `RETURNING`, and a bare table name there is read as a *column* first --
    /// so `area.area`, a geography column in a table of the same name, made
    /// `to_jsonb("area")` the shape rather than the row. The alias is a name
    /// no column has.
    fn under_alias(mut self, alias: &str) -> Self {
        // The root moves with it: this is the outermost table being renamed,
        // not a step into another one.
        if self.root_ref == self.sql_ref {
            self.root_ref = postrust_sql::escape_ident(alias);
        }
        self.sql_ref = postrust_sql::escape_ident(alias);
        self.row_ref = postrust_sql::escape_ident(alias);
        self
    }

    /// The same, able to follow relationships.
    fn with_resolution(
        mut self,
        cache: &'a SchemaCache,
        relationships: &'a HashMap<String, Vec<RelationshipField>>,
    ) -> Self {
        self.resolution = Some(WhereResolution {
            cache,
            relationships,
        });
        self
    }

    /// A scope over an aliased table, able to follow relationships.
    #[allow(clippy::too_many_arguments)]
    fn for_alias(
        schema: &str,
        table: &str,
        alias: &str,
        type_name: &str,
        cache: &'a SchemaCache,
        relationships: &'a HashMap<String, Vec<RelationshipField>>,
        names: &'a crate::names::NameOverrides,
    ) -> Self {
        Self {
            qualified: postrust_core::api_request::QualifiedIdentifier::new(schema, table),
            sql_ref: postrust_sql::escape_ident(alias),
            row_ref: postrust_sql::escape_ident(alias),
            type_name: type_name.to_string(),
            root_ref: postrust_sql::escape_ident(alias),
            root_qualified: postrust_core::api_request::QualifiedIdentifier::new(schema, table),
            names,
            resolution: Some(WhereResolution {
                cache,
                relationships,
            }),
            caller: None,
            negated: false,
        }
    }

    /// A scope over an aliased table, for the inside of an `EXISTS`.
    /// A scope over the *other* table of a relationship, under an alias.
    ///
    /// The child's own qualified name, not the parent's: a comparison inside
    /// an `EXISTS` is against the child's columns, so it is the child's types
    /// and the child's renames that decide how to write it.
    fn aliased(
        schema: &str,
        table: &str,
        alias: &str,
        type_name: &str,
        from: &WhereScope<'a>,
    ) -> Self {
        Self {
            qualified: postrust_core::api_request::QualifiedIdentifier::new(schema, table),
            sql_ref: postrust_sql::escape_ident(alias),
            row_ref: postrust_sql::escape_ident(alias),
            type_name: type_name.to_string(),
            // Carried, not replaced: `$` names the table the predicate began
            // at, which is the whole point of descending with it.
            root_ref: from.root_ref.clone(),
            root_qualified: from.root_qualified.clone(),
            names: from.names,
            resolution: from.resolution.as_ref().map(|r| WhereResolution {
                cache: r.cache,
                relationships: r.relationships,
            }),
            // Carried across the relationship: the caller does not change on
            // the way into an EXISTS, and the far side has its own permission
            // to be narrowed by.
            caller: from.caller,
            negated: from.negated,
        }
    }

    /// Narrow what this scope's predicates may reach to one caller.
    pub fn for_caller(mut self, caller: crate::role::Caller<'a>) -> Self {
        self.caller = Some(caller);
        self
    }

    /// The same scope with no caller: what a permission's own predicate is
    /// evaluated as. See `PERMISSION`.
    fn as_system(&self) -> WhereScope<'a> {
        WhereScope {
            qualified: self.qualified.clone(),
            sql_ref: self.sql_ref.clone(),
            row_ref: self.row_ref.clone(),
            type_name: self.type_name.clone(),
            // The root moves here. `$` in a permission names the table the
            // permission is *written on*, which is this one -- not whatever
            // table the query happened to start at. Reading `dml_rbp_tasks`
            // through a project's `where: {tasks: {...}}` compared the task's
            // grant against a column of `dml_rbp_projects` until this, and
            // answered with rows the role may not see.
            root_ref: self.sql_ref.clone(),
            root_qualified: self.qualified.clone(),
            names: self.names,
            resolution: self.resolution.as_ref().map(|r| WhereResolution {
                cache: r.cache,
                relationships: r.relationships,
            }),
            caller: None,
            negated: self.negated,
        }
    }

    /// The same scope on the other side of a `_not`.
    fn negation(&self) -> WhereScope<'a> {
        WhereScope {
            qualified: self.qualified.clone(),
            sql_ref: self.sql_ref.clone(),
            row_ref: self.row_ref.clone(),
            type_name: self.type_name.clone(),
            root_ref: self.root_ref.clone(),
            root_qualified: self.root_qualified.clone(),
            names: self.names,
            resolution: self.resolution.as_ref().map(|r| WhereResolution {
                cache: r.cache,
                relationships: r.relationships,
            }),
            caller: self.caller,
            negated: !self.negated,
        }
    }

    /// What a field name refers to, as SQL: a column of this table, or the
    /// call that produces a computed field.
    ///
    /// A computed field is in the boolean expression because it is on the type
    /// -- `where: {sum_float_offset: {_gt: 5}}` is a question a client can
    /// write -- and reading it as a column answered `column
    /// float_test.sum_float_offset does not exist`.
    fn column(&self, name: &str) -> String {
        let column = self.column_name(name);
        let plain = format!("{}.{}", self.sql_ref, postrust_sql::escape_ident(column));
        let Some(cache) = self.resolution.as_ref().map(|r| r.cache) else {
            return plain;
        };
        let Some(table) = cache.get_table(&self.qualified) else {
            return plain;
        };
        if table.get_column(column).is_some() {
            return plain;
        }
        let function = self
            .names
            .computed_source(&table.schema, &table.name, name)
            .unwrap_or(name);
        match table.get_computed_column(function) {
            Some(definition) => {
                computed_call(definition, &format!("{}.*", self.row_ref), &self.row_ref)
            }
            None => plain,
        }
    }

    /// The column behind a field name.
    fn column_name<'n>(&'n self, name: &'n str) -> &'n str {
        self.names
            .column_source(&self.qualified.schema, &self.qualified.name, name)
            .unwrap_or(name)
    }

    /// The PostgreSQL type of one of this table's columns, where it can be
    /// found. A spatial comparison needs it: the same function takes a
    /// geometry or a geography and the operand has to be cast to match.
    fn column_type(&self, name: &str) -> Option<String> {
        let cache = self.resolution.as_ref()?.cache;
        let table = cache.get_table(&self.qualified)?;
        table
            .get_column(self.column_name(name))
            .map(|c| c.nominal_type.clone())
    }

    /// The other side of a column-to-column comparison, as SQL.
    ///
    /// Hasura writes the operand two ways. A bare name is a column of *this*
    /// table -- `{"bid_price": {"$cgt": "price"}}` compares two columns of one
    /// auction. `["$", "name"]` is a column of the table the permission is
    /// written on, which is what makes the form useful inside a predicate over
    /// a relationship: `{"item": {"item_quantity": {"_cgte": ["$",
    /// "order_cart_quantity"]}}}` asks whether the item has as many in stock
    /// as the cart is asking for, and the cart is the outer row.
    ///
    /// Nothing else is accepted. A longer path would walk relationships to
    /// reach the column, which Hasura allows and no case here writes -- and
    /// reading it wrongly would widen a permission rather than narrow it.
    fn other_column(
        &self,
        operand: &serde_json::Value,
        op: &str,
    ) -> Result<String, async_graphql::Error> {
        use serde_json::Value;

        let refused = |what: &str| {
            async_graphql::Error::new(format!(
                "the \"{}\" comparison takes the name of a column, {}",
                op, what
            ))
        };
        let (against, qualified, name) = match operand {
            Value::String(name) => (&self.sql_ref, &self.qualified, name.as_str()),
            Value::Array(path) => match path.as_slice() {
                [Value::String(name)] => (&self.sql_ref, &self.qualified, name.as_str()),
                [Value::String(root), Value::String(name)] if root == "$" => {
                    (&self.root_ref, &self.root_qualified, name.as_str())
                }
                _ => return Err(refused("or [\"$\", \"a column\"]")),
            },
            _ => return Err(refused("written as a string")),
        };
        // Read against whichever table it belongs to, since a rename is
        // per-table and the two are not the same table.
        let column = self
            .names
            .column_source(&qualified.schema, &qualified.name, name)
            .unwrap_or(name);
        Ok(format!(
            "{}.{}",
            against,
            postrust_sql::escape_ident(column)
        ))
    }

    /// The relationship a predicate is following, where there is one.
    ///
    /// Looked up in the schema's own map first, which is the answer for every
    /// relationship the role can read. A permission may name one it cannot:
    /// role `Artist` reads `Track` and filters it by `{"Artist": {"id": ...}}`
    /// while having no permission on `Artist` at all, so that relationship is
    /// in no schema this role is served. The catalogue still has it -- the
    /// cache a scope resolves against is the unreduced one -- and the
    /// relationship is derived from it there.
    ///
    /// Deriving it cannot let a client reach a hidden table: a key that is not
    /// a field of the boolean expression is refused before any of this runs,
    /// and the only writer of such a key is a permission.
    fn relationship(&self, name: &str) -> Option<std::borrow::Cow<'a, RelationshipField>> {
        let resolution = self.resolution.as_ref()?;
        let published = resolution
            .relationships
            .get(&self.type_name)
            .and_then(|fields| fields.iter().find(|r| r.name == name));
        if let Some(found) = published {
            return Some(std::borrow::Cow::Borrowed(found));
        }

        let table = resolution.cache.get_table(&self.qualified)?;

        // A relationship metadata declares, which may be a mapped join the
        // catalogue has never heard of. `message.members` is one, and a
        // permission on `message` is written through it -- so this is not a
        // convenience: without it that filter cannot be compiled at all and
        // the read is refused rather than narrowed.
        if let Some(declared) = self
            .names
            .declared_relationships(&table.schema, &table.name)
        {
            if let Some(entry) = declared.iter().find(|entry| entry.name == name) {
                // Reached by a mapping, which the catalogue has never heard
                // of.
                let target = entry
                    .target(&table.schema)
                    .map(|(_, target)| target)
                    .unwrap_or_default();
                if let Some(field) = crate::schema::mapped_relationship_field(
                    entry,
                    table,
                    resolution.cache,
                    &table.schema,
                    &target,
                    &target,
                    &target,
                ) {
                    return Some(std::borrow::Cow::Owned(field));
                }
                // Or by a key, under the name the declaration gives it --
                // which is the only place that name is written down now that
                // a declaration carries it.
                if let Some(key) = entry.using.as_deref() {
                    if let Some(found) = resolution
                        .cache
                        .get_relationships(&self.qualified, &table.schema)
                        .into_iter()
                        .flatten()
                        .find(|rel| {
                            crate::schema::relationship_keys(rel)
                                .iter()
                                .any(|found| found == key)
                        })
                    {
                        return Some(std::borrow::Cow::Owned(
                            crate::schema::relationship::RelationshipField::from_relationship_named(
                                found,
                                &found.foreign_table().name,
                                Some(&entry.name),
                            ),
                        ));
                    }
                }
            }
        }

        resolution
            .cache
            .get_relationships(&self.qualified, &table.schema)?
            .iter()
            .find_map(|rel| {
                let given = crate::schema::relationship_keys(rel)
                    .iter()
                    .find_map(|key| self.names.relationship(&table.schema, &table.name, key));
                // The target's own name stands in for its GraphQL type, which
                // this role has none of. Nothing reads it but the lookup
                // above, and that lookup will land here again.
                let field = RelationshipField::from_relationship_named(
                    rel,
                    &rel.foreign_table().name,
                    given,
                );
                (field.name == name).then_some(std::borrow::Cow::Owned(field))
            })
    }
}

/// The SQL operator behind a column-to-column comparison, where this is one.
///
/// `_ceq`, `_cne`, `_cgt`, `_cgte`, `_clt`, `_clte`: the `c` is for column.
/// Only a permission writes these -- no boolean expression a client can write
/// has them, because a client has no way to name the row a comparison would be
/// against. A permission does: `{"bid_price": {"$cgt": "price"}}` on `auction`
/// grants the rows whose bid has passed the reserve, which is a fact about the
/// row rather than about the caller.
fn column_comparison(op: &str) -> Option<&'static str> {
    Some(match op {
        "_ceq" => "=",
        "_cne" => "<>",
        "_cgt" => ">",
        "_cgte" => ">=",
        "_clt" => "<",
        "_clte" => "<=",
        _ => return None,
    })
}

/// One boolean expression, as SQL. `None` where it constrains nothing.
/// Refuse what is not an expression where one belongs.
///
/// A null there -- written, or a variable nobody set -- was read as no
/// condition at all, and no condition is every row: `delete_project(where:
/// {owner: null})` deleted every project the role could. Hasura refuses it
/// ("expected an object ... but found null"), and a filter that is not there
/// is not one to guess at.
fn expression(value: &serde_json::Value, under: &str) -> Result<(), async_graphql::Error> {
    match value {
        serde_json::Value::Object(_) => Ok(()),
        other => Err(validation_error(format!(
            "expected an object for the expression under \"{}\", but found {}",
            under,
            match other {
                serde_json::Value::Null => "null".to_string(),
                other => other.to_string(),
            }
        ))),
    }
}

fn build_condition(
    value: &serde_json::Value,
    scope: &WhereScope<'_>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
) -> Result<Option<String>, async_graphql::Error> {
    let serde_json::Value::Object(map) = value else {
        return Ok(None);
    };

    let mut conditions: Vec<String> = Vec::new();

    for (key, val) in map {
        match key.as_str() {
            // An empty `_and` is true and an empty `_or` is false, which is
            // what SQL's own identities give: nothing to AND constrains
            // nothing, nothing to OR matches nothing.
            //
            // A member that constrains nothing, `{}`, is true of every row,
            // and so is an `_or` it is in: that is how Hasura reads it. Here
            // it is left out of an `_or`, which lets fewer rows through --
            // except under a `_not`, where the fewer the `_or` matches the
            // more get through: `_not: {_or: [{}]}` was every row, and is no
            // row in Hasura. So there it is read as Hasura reads it, and
            // either way no more rows match than Hasura would give.
            "_and" | "_or" => {
                // One expression where a list belongs is a list of one: the
                // coercion GraphQL gives every list input, and Hasura with it.
                let one;
                let members = match val {
                    serde_json::Value::Array(members) => members,
                    serde_json::Value::Object(_) => {
                        one = vec![val.clone()];
                        &one
                    }
                    _ => {
                        return Err(async_graphql::Error::new(format!(
                            "\"{}\" takes a list of expressions",
                            key
                        )))
                    }
                };
                let mut parts = Vec::new();
                let mut unconstrained = false;
                for member in members {
                    expression(member, key)?;
                    match build_condition(member, scope, param_idx, values, alias_counter)? {
                        Some(sql) => parts.push(sql),
                        None => unconstrained = true,
                    }
                }
                if key == "_or" && unconstrained && scope.negated {
                    conditions.push("true".to_string());
                    continue;
                }
                if parts.is_empty() {
                    if key == "_or" {
                        conditions.push("false".to_string());
                    }
                    continue;
                }
                let joiner = if key == "_and" { " AND " } else { " OR " };
                conditions.push(format!("({})", parts.join(joiner)));
            }
            "_not" => {
                expression(val, key)?;
                match build_condition(val, &scope.negation(), param_idx, values, alias_counter)? {
                    Some(sql) => conditions.push(format!("NOT ({})", sql)),
                    // An expression that constrains nothing is true of every
                    // row, and its negation is true of none. Leaving it out,
                    // as for the others, would read `{"_not": {}}` as every
                    // row where Hasura reads it as no row -- and in a
                    // permission's filter that is the whole table.
                    None => conditions.push("false".to_string()),
                }
            }
            // A permission's own predicate, which is the server's rather
            // than the caller's. See `PERMISSION`.
            PERMISSION => {
                if let Some(sql) =
                    build_condition(val, &scope.as_system(), param_idx, values, alias_counter)?
                {
                    conditions.push(sql);
                }
            }
            // A question about a table nothing relates this one to. Only a
            // permission writes it; no client can, because no boolean
            // expression has the field.
            "_exists" => {
                conditions.push(table_exists_sql(
                    val,
                    scope,
                    param_idx,
                    values,
                    alias_counter,
                )?);
            }
            // A relationship is filtered by filtering the rows at its other
            // end. `where: {articles: {title: {_eq: "x"}}}` keeps the authors
            // that have such an article -- an `EXISTS` correlated back to the
            // parent row, which is also what it means for a to-one
            // relationship, where the subquery simply cannot match twice.
            name if scope.relationship(name).is_some() => {
                expression(val, key)?;
                let relationship = scope.relationship(name).expect("just checked");
                conditions.push(exists_sql(
                    &relationship,
                    val,
                    scope,
                    param_idx,
                    values,
                    alias_counter,
                )?);
            }
            // A question about the whole related set rather than about any
            // one row of it. `where: {articles_aggregate: {count: {predicate:
            // {_gt: 2}}}}` keeps the authors with more than two articles,
            // which no `EXISTS` over one article can say.
            name if scope.column_type(name).is_none()
                && name
                    .strip_suffix("_aggregate")
                    .and_then(|rel| scope.relationship(rel))
                    .is_some_and(|rel| rel.is_list) =>
            {
                let relationship = name
                    .strip_suffix("_aggregate")
                    .and_then(|rel| scope.relationship(rel))
                    .expect("just checked");
                expression(val, key)?;
                conditions.push(aggregate_predicate_sql(
                    &relationship,
                    val,
                    scope,
                    param_idx,
                    values,
                    alias_counter,
                )?);
            }
            column => {
                let quoted = scope.column(column);
                match val {
                    serde_json::Value::Object(ops) => {
                        let column_type = scope.column_type(column);
                        for (op, operand) in ops {
                            // A comparison against another column rather than
                            // against a value, which only a permission can
                            // write. It needs the scope to say *which* column,
                            // so it is answered here rather than in
                            // `comparison_sql`, which sees one side.
                            if let Some(other) = column_comparison(op) {
                                conditions.push(format!(
                                    "{} {} {}",
                                    quoted,
                                    other,
                                    scope.other_column(operand, op)?
                                ));
                                continue;
                            }
                            conditions.push(comparison_sql(
                                &quoted,
                                column,
                                column_type.as_deref(),
                                op,
                                operand,
                                param_idx,
                                values,
                            )?);
                        }
                    }
                    // `{id: 1}` rather than `{id: {_eq: 1}}`. Not a spelling
                    // Hasura accepts, but one that costs nothing to read and
                    // that hand-written queries reach for.
                    other => {
                        conditions.push(format!("{} = ${}", quoted, param_idx));
                        values.push(other.clone());
                        *param_idx += 1;
                    }
                }
            }
        }
    }

    Ok(if conditions.is_empty() {
        None
    } else if conditions.len() == 1 {
        conditions.pop()
    } else {
        Some(conditions.join(" AND "))
    })
}

/// A predicate over a relationship, as a correlated `EXISTS`.
///
/// Only a plain key join is expressible this way. A many-to-many through a
/// junction and a computed relationship both need more than a pair of columns
/// to correlate on, and saying so is the only honest answer -- reading the
/// predicate as though it constrained nothing would return every parent row.
fn exists_sql(
    relationship: &RelationshipField,
    child_expression: &serde_json::Value,
    scope: &WhereScope<'_>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
) -> Result<String, async_graphql::Error> {
    let cache = scope.resolution.as_ref().map(|r| r.cache).ok_or_else(|| {
        async_graphql::Error::new(format!(
            "filtering on the relationship \"{}\" is not available here",
            relationship.name
        ))
    })?;

    let plan = postrust_core::embed::EmbedPlan::resolve(&relationship.relationship, cache)
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;

    if plan.junction.is_some() || (plan.function.is_none() && plan.columns.is_empty()) {
        return Err(async_graphql::Error::new(format!(
            "filtering on \"{}\" is not supported: it is reached through a junction \
             rather than by a key",
            relationship.name
        )));
    }

    *alias_counter += 1;
    let alias = format!("pgrst_rel_{}", alias_counter);
    let child_scope = WhereScope::aliased(
        &plan.foreign_schema,
        &plan.foreign_table,
        &alias,
        &relationship.target_type,
        scope,
    );

    // A computed relationship is correlated by argument -- the function takes
    // the parent row -- where a key relationship is correlated by columns.
    let (source, mut correlation) = match &plan.function {
        Some(function) => (
            computed_relationship_call(cache, &plan, function, &scope.row_ref),
            Vec::new(),
        ),
        None => {
            let mut columns = Vec::with_capacity(plan.columns.len());
            for (parent_column, child_column) in &plan.columns {
                columns.push(format!(
                    "{} = {}",
                    scope.column(parent_column),
                    child_scope.column(child_column)
                ));
            }
            (
                format!(
                    "{}.{}",
                    postrust_sql::escape_ident(&plan.foreign_schema),
                    postrust_sql::escape_ident(&plan.foreign_table)
                ),
                columns,
            )
        }
    };

    let child_condition = build_condition(
        child_expression,
        &child_scope,
        param_idx,
        values,
        alias_counter,
    )?;
    if let Some(sql) = child_condition {
        correlation.push(format!("({})", sql));
    }

    // The far side's own permission. `where: {author: {name: {_eq: "Ann"}}}`
    // asks whether a related row exists, and a row this caller may not read is
    // one it may not learn the existence of either -- so the child's filter
    // narrows the EXISTS exactly as it narrows a read of the same table.
    if let Some(sql) = related_permission_sql(&child_scope, param_idx, values, alias_counter)? {
        correlation.push(sql);
    }
    if correlation.is_empty() {
        correlation.push("true".to_string());
    }

    Ok(format!(
        "EXISTS (SELECT 1 FROM {} AS {} WHERE {})",
        source,
        postrust_sql::escape_ident(&alias),
        correlation.join(" AND ")
    ))
}

/// `_exists`, the predicate only a permission can write, as SQL.
///
/// ```json
/// {"_exists": {"_table": "user", "_where": {"id": "X-Hasura-User-Id",
///                                           "is_admin": true}}}
/// ```
///
/// It asks whether a row exists in *another* table -- one no foreign key
/// relates to this one. That is how Hasura writes "the caller is an
/// administrator" without asking the caller to say so: the row that decides it
/// lives in a table of its own, and whether the account this predicate guards
/// is readable does not depend on which account it is.
///
/// So the subselect is **uncorrelated**, which is the whole difference from
/// the `EXISTS` a relationship predicate builds. There are no key columns to
/// join on -- if there were, the permission would have been written as a
/// relationship -- and the `_where` is read against the named table's columns
/// alone.
///
/// The caller's own permissions are not applied inside it, and that is not an
/// oversight. The point of `_exists` is to consult a table the role has no
/// access to: in Hasura's corpus the role that reads `account` through this
/// predicate may not read `public.user` at all. Narrowing the subselect to
/// what the caller may read would make the predicate refuse itself.
fn table_exists_sql(
    spec: &serde_json::Value,
    scope: &WhereScope<'_>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
) -> Result<String, async_graphql::Error> {
    let Some((schema, table)) = crate::role::exists_target(spec, &scope.qualified.schema) else {
        return Err(async_graphql::Error::new(
            "\"_exists\" needs a \"_table\" to look in",
        ));
    };

    // The name comes from a permission document rather than from a request,
    // but it still reaches SQL, and a table that is not there would reach it as
    // a syntax error at the far end rather than as an answer here.
    let qualified = postrust_core::api_request::QualifiedIdentifier::new(&schema, &table);
    if scope
        .resolution
        .as_ref()
        .is_some_and(|r| r.cache.get_table(&qualified).is_none())
    {
        return Err(async_graphql::Error::new(format!(
            "\"_exists\" names a table this server does not have: \"{}.{}\"",
            schema, table
        )));
    }

    *alias_counter += 1;
    let alias = format!("pgrst_exists_{}", alias_counter);
    // The type this table is exposed as, which is the key into the
    // relationship map -- so a `_where` may follow the named table's own
    // relationships, the way any other predicate over it could.
    let type_name = scope
        .names
        .base_name(&schema, &table)
        .unwrap_or(&table)
        .to_string();
    let mut inner = WhereScope::aliased(&schema, &table, &alias, &type_name, scope);
    // See above: the predicate is the permission, so it is not itself
    // subject to one.
    inner.caller = None;

    let condition = match spec.get("_where") {
        Some(predicate) => build_condition(predicate, &inner, param_idx, values, alias_counter)?,
        None => None,
    };

    Ok(format!(
        "EXISTS (SELECT 1 FROM {}.{} AS {} WHERE {})",
        postrust_sql::escape_ident(&schema),
        postrust_sql::escape_ident(&table),
        postrust_sql::escape_ident(&alias),
        condition.unwrap_or_else(|| "true".to_string())
    ))
}

/// The select permission on a related table, as a condition over its alias.
///
/// Everything a request can ask about a row's relatives -- whether one exists,
/// how many there are, which sorts first -- is answered from the relatives the
/// caller may read, and this is what narrows them. `None` where nothing does:
/// a scope with no caller is a permission's own predicate, which the server
/// evaluates as itself.
///
/// Through `permission_predicate` rather than `role::read_predicate`, so the
/// far side's filter is marked as the server's own -- see `PERMISSION`.
/// Without the mark it was compiled as the caller, and a filter that follows a
/// relationship of its own then needed a permission on *that* table:
/// `dml_rbp_tasks` is filtered through `grants`, which the role reading tasks
/// may not read.
fn related_permission_sql(
    scope: &WhereScope<'_>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
) -> Result<Option<String>, async_graphql::Error> {
    let Some(caller) = &scope.caller else {
        return Ok(None);
    };
    let permission = permission_predicate(
        caller,
        scope.names,
        &scope.qualified.schema,
        &scope.qualified.name,
    )?;
    let Some(predicate) = permission else {
        return Ok(None);
    };
    Ok(
        build_condition(&predicate, scope, param_idx, values, alias_counter)?
            .map(|sql| format!("({})", sql)),
    )
}

/// A predicate over an aggregate of a related set, as SQL.
///
/// `{count: {predicate: {_gt: 2}, filter: {...}}}` becomes a scalar subselect
/// correlated back to the parent row, compared the way any column is:
///
/// ```text
/// (SELECT count(*) FROM "public"."article" AS pgrst_rel_1
///   WHERE "author"."id" = pgrst_rel_1."author_id" AND (...)) > $1
/// ```
///
/// A scalar subselect rather than an `EXISTS`, because the answer is a number
/// or a truth value and not whether a row is there -- and because over no rows
/// at all `count` is zero and `bool_and` is null, which is what SQL says and
/// what a client asking "no articles" is relying on.
fn aggregate_predicate_sql(
    relationship: &RelationshipField,
    expression: &serde_json::Value,
    scope: &WhereScope<'_>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
) -> Result<String, async_graphql::Error> {
    let serde_json::Value::Object(over) = expression else {
        return Ok("true".to_string());
    };

    let cache = scope.resolution.as_ref().map(|r| r.cache).ok_or_else(|| {
        async_graphql::Error::new(format!(
            "filtering on the relationship \"{}\" is not available here",
            relationship.name
        ))
    })?;
    let plan = postrust_core::embed::EmbedPlan::resolve(&relationship.relationship, cache)
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    if plan.junction.is_some() || (plan.function.is_none() && plan.columns.is_empty()) {
        return Err(async_graphql::Error::new(format!(
            "aggregating over \"{}\" is not supported: it is reached through a junction \
             rather than by a key",
            relationship.name
        )));
    }

    let mut conditions: Vec<String> = Vec::new();
    // A question about the set that asks nothing, or asks it of a null, was
    // "true" of every row: see `expression`.
    if over.is_empty() {
        return Err(validation_error(format!(
            "\"{}_aggregate\" needs something to ask of the rows, such as \"count\"",
            relationship.name
        )));
    }
    for (function, spec) in over {
        let serde_json::Value::Object(spec) = spec else {
            return Err(validation_error(format!(
                "\"{}\" over \"{}\" takes an object with a predicate",
                function, relationship.name
            )));
        };
        let Some(predicate) = spec.get("predicate").filter(|p| !p.is_null()) else {
            return Err(validation_error(format!(
                "\"{}\" over \"{}\" needs a predicate",
                function, relationship.name
            )));
        };

        *alias_counter += 1;
        let alias = format!("pgrst_agg_{}", alias_counter);
        let child_scope = WhereScope::aliased(
            &plan.foreign_schema,
            &plan.foreign_table,
            &alias,
            &relationship.target_type,
            scope,
        );

        // Correlated the way an `EXISTS` over the same relationship is: by
        // the key, or by handing the parent row to the function.
        let (source, mut correlation) = match &plan.function {
            Some(routine) => (
                computed_relationship_call(cache, &plan, routine, &scope.row_ref),
                Vec::new(),
            ),
            None => {
                let mut columns = Vec::with_capacity(plan.columns.len());
                for (parent_column, child_column) in &plan.columns {
                    columns.push(format!(
                        "{} = {}",
                        scope.column(parent_column),
                        child_scope.column(child_column)
                    ));
                }
                (
                    format!(
                        "{}.{}",
                        postrust_sql::escape_ident(&plan.foreign_schema),
                        postrust_sql::escape_ident(&plan.foreign_table)
                    ),
                    columns,
                )
            }
        };
        // `filter` narrows what is aggregated, and is an ordinary boolean
        // expression over the child.
        if let Some(filter) = spec.get("filter").filter(|f| !f.is_null()) {
            if let Some(sql) =
                build_condition(filter, &child_scope, param_idx, values, alias_counter)?
            {
                correlation.push(format!("({})", sql));
            }
        }
        // The far side's own permission, as in `exists_sql`: "more than five
        // articles" is a question about the articles this caller may read,
        // and counting the others would answer it from rows it may not.
        if let Some(sql) = related_permission_sql(&child_scope, param_idx, values, alias_counter)? {
            correlation.push(sql);
        }
        if correlation.is_empty() {
            correlation.push("true".to_string());
        }

        let arguments = spec.get("arguments").filter(|a| !a.is_null());
        let distinct = matches!(spec.get("distinct"), Some(serde_json::Value::Bool(true)));
        let (aggregate, operand_type) = match function.as_str() {
            "count" => {
                let columns: Vec<String> = match arguments {
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .map(|column| child_scope.column(column))
                        .collect(),
                    Some(serde_json::Value::String(one)) => vec![child_scope.column(one)],
                    _ => Vec::new(),
                };
                let counted = match columns.len() {
                    0 => "*".to_string(),
                    1 => columns.into_iter().next().unwrap_or_default(),
                    _ => format!("({})", columns.join(", ")),
                };
                let counted = match distinct && counted != "*" {
                    true => format!("DISTINCT {}", counted),
                    false => counted,
                };
                (format!("count({})", counted), "integer")
            }
            "bool_and" | "bool_or" => {
                let Some(column) = arguments.and_then(|a| a.as_str()) else {
                    return Err(validation_error(format!(
                        "\"{}\" over \"{}\" needs the column to fold",
                        function, relationship.name
                    )));
                };
                (
                    format!("{}({})", function, child_scope.column(column)),
                    "boolean",
                )
            }
            other => {
                return Err(validation_error(format!(
                    "\"{}\" is not an aggregate a predicate can be written over",
                    other
                )))
            }
        };

        let subselect = format!(
            "(SELECT {} FROM {} AS {} WHERE {})",
            aggregate,
            source,
            postrust_sql::escape_ident(&alias),
            correlation.join(" AND ")
        );
        let serde_json::Value::Object(operators) = predicate else {
            return Err(validation_error(format!(
                "the predicate on \"{}\" is not a comparison",
                function
            )));
        };
        for (operator, operand) in operators {
            conditions.push(comparison_sql(
                &subselect,
                function,
                Some(operand_type),
                operator,
                operand,
                param_idx,
                values,
            )?);
        }
    }

    Ok(match conditions.is_empty() {
        true => "true".to_string(),
        false => format!("({})", conditions.join(" AND ")),
    })
}

/// One spatial comparison, as a PostGIS call.
///
/// The operand arrives as GeoJSON, which is what Hasura accepts and what a
/// client sends, so it is parsed by `ST_GeomFromGeoJSON` rather than bound as
/// a shape. The cast that follows is the column's own type: the same function
/// takes a geometry or a geography and picking the wrong one is not an
/// overload PostGIS has.
#[allow(clippy::too_many_arguments)]
fn postgis_sql(
    quoted: &str,
    column_type: Option<&str>,
    function: &str,
    op: &str,
    operand: &serde_json::Value,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<String, async_graphql::Error> {
    let is_geography = column_type == Some("geography");
    let mut shape = |value: &serde_json::Value, param_idx: &mut usize| -> String {
        let placeholder = format!("${}", param_idx);
        *param_idx += 1;
        values.push(value.clone());
        match is_geography {
            true => format!("ST_GeomFromGeoJSON({})::geography", placeholder),
            false => format!("ST_GeomFromGeoJSON({})", placeholder),
        }
    };

    match op {
        // `{distance, from}`: the shape and how far from it.
        "_st_d_within" | "_st_3d_d_within" => {
            let serde_json::Value::Object(spec) = operand else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" takes {{distance, from}}",
                    op
                )));
            };
            let Some(from) = spec.get("from") else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" needs a shape to measure from",
                    op
                )));
            };
            let Some(distance) = spec.get("distance") else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" needs a distance",
                    op
                )));
            };
            let from_sql = shape(from, param_idx);
            let distance_sql = format!("${}", param_idx);
            *param_idx += 1;
            values.push(distance.clone());
            // On a sphere the answer depends on which sphere: `ST_DWithin`
            // over geography measures on the spheroid by default and on a
            // perfect sphere when told not to, and the two disagree by enough
            // to change which rows come back. Geometry has no such argument.
            let spheroid = match (is_geography, spec.get("use_spheroid")) {
                (true, Some(use_spheroid)) if !use_spheroid.is_null() => {
                    let placeholder = format!("${}", param_idx);
                    *param_idx += 1;
                    values.push(use_spheroid.clone());
                    format!(", {}::boolean", placeholder)
                }
                _ => String::new(),
            };
            Ok(format!(
                "{}({}, {}, {}::float8{})",
                function, quoted, from_sql, distance_sql, spheroid
            ))
        }
        // A raster against another raster, bound as one rather than parsed.
        "_st_intersects_rast" => {
            let placeholder = format!("${}", param_idx);
            *param_idx += 1;
            values.push(operand.clone());
            Ok(format!("{}({}, {}::raster)", function, quoted, placeholder))
        }
        // A raster against a shape, in one band or in any.
        "_st_intersects_geom_nband" | "_st_intersects_nband_geom" => {
            let serde_json::Value::Object(spec) = operand else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" takes an object",
                    op
                )));
            };
            let Some(geometry) = spec.get("geommin") else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" needs a shape",
                    op
                )));
            };
            let band = spec.get("nband").filter(|v| !v.is_null());
            let geometry_sql = shape(geometry, param_idx);
            Ok(match band {
                None => format!("{}({}, {})", function, quoted, geometry_sql),
                Some(band) => {
                    let placeholder = format!("${}", param_idx);
                    *param_idx += 1;
                    values.push(band.clone());
                    // `ST_Intersects(raster, nband, geometry)` is the spelling
                    // with a band; the argument order is PostGIS's, not the
                    // input's.
                    format!(
                        "{}({}, {}::int, {})",
                        function, quoted, placeholder, geometry_sql
                    )
                }
            })
        }
        // Everything else is the relation between this shape and one other.
        _ => {
            let other = shape(operand, param_idx);
            Ok(format!("{}({}, {})", function, quoted, other))
        }
    }
}

/// A list of values as an array PostgreSQL will read.
///
/// Bound one element at a time rather than as one parameter. A JSON array
/// arrives as the text `["a","b"]`, which is not an array literal -- PostgreSQL
/// answers `malformed array literal` and means it.
fn sql_array(
    items: &[serde_json::Value],
    cast: &str,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
) -> String {
    if items.is_empty() {
        return format!("ARRAY[]::{}", cast);
    }
    let placeholders: Vec<String> = items
        .iter()
        .map(|item| {
            let placeholder = format!("${}", param_idx);
            *param_idx += 1;
            values.push(item.clone());
            placeholder
        })
        .collect();
    format!("ARRAY[{}]::{}", placeholders.join(", "), cast)
}

/// One comparison against one column.
#[allow(clippy::too_many_arguments)]
fn comparison_sql(
    quoted: &str,
    column: &str,
    column_type: Option<&str>,
    op: &str,
    operand: &serde_json::Value,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<String, async_graphql::Error> {
    // `_cast` is not a comparison but a change of what is being compared: the
    // column becomes another type and the comparisons inside it apply to that.
    // A geometry and a geography answer different questions about the same
    // shape -- one on a plane, one on a sphere -- and this is how a client asks
    // for the other without the schema carrying two columns.
    if op == "_cast" {
        let serde_json::Value::Object(casts) = operand else {
            return Err(async_graphql::Error::new(
                "_cast takes an object naming the type to compare as",
            ));
        };
        let mut conditions = Vec::new();
        for (target, comparisons) in casts {
            // The GraphQL name of what is being compared as, and the
            // PostgreSQL type behind it. `String` is the one that differs:
            // a document compared as text is compared as `text`.
            let pg_type = match target.as_str() {
                "geometry" | "geography" => target.as_str(),
                "String" => "text",
                _ => {
                    return Err(async_graphql::Error::new(format!(
                        "cannot compare \"{}\" as \"{}\"",
                        column, target
                    )))
                }
            };
            // A null here was no condition: see `expression`.
            expression(comparisons, target)?;
            let serde_json::Value::Object(ops) = comparisons else {
                continue;
            };
            let cast = format!("{}::{}", quoted, pg_type);
            for (nested_op, nested_operand) in ops {
                conditions.push(comparison_sql(
                    &cast,
                    column,
                    Some(pg_type),
                    nested_op,
                    nested_operand,
                    param_idx,
                    values,
                )?);
            }
        }
        return Ok(match conditions.len() {
            0 => "true".to_string(),
            1 => conditions.pop().expect("just counted"),
            _ => format!("({})", conditions.join(" AND ")),
        });
    }

    // A spatial relation is a function of two shapes rather than an operator
    // between them, so it is written before the operator table is consulted.
    if let Some(function) = crate::input::bool_exp::postgis_function(op) {
        return postgis_sql(
            quoted,
            column_type,
            function,
            op,
            operand,
            param_idx,
            values,
        );
    }

    // A tree comparison is an operator, but one whose operand has to be cast:
    // `?` is "any of these labels" for an ltree and "has this key" for a
    // jsonb, and PostgreSQL tells them apart by the operand's type alone.
    if let Some((operator, cast)) = crate::input::bool_exp::ltree_operator(op) {
        if cast.ends_with("[]") {
            let items = operand.as_array().ok_or_else(|| {
                async_graphql::Error::new(format!(
                    "the \"{}\" comparison on \"{}\" takes a list",
                    op, column
                ))
            })?;
            return Ok(format!(
                "{} {} {}",
                quoted,
                operator,
                sql_array(items, cast, param_idx, values)
            ));
        }
        let placeholder = format!("${}", param_idx);
        *param_idx += 1;
        values.push(operand.clone());
        return Ok(format!("{} {} {}::{}", quoted, operator, placeholder, cast));
    }

    // The path language is a query over the document rather than a comparison
    // against one, so it is a function of the column and the path: `_exists`
    // asks whether the path selects anything, `_match` whether the predicate
    // it ends in holds.
    if let Some(function) = match op {
        "_jsonb_path_exists" => Some("jsonb_path_exists"),
        "_jsonb_path_match" => Some("jsonb_path_match"),
        _ => None,
    } {
        let placeholder = format!("${}", param_idx);
        *param_idx += 1;
        values.push(operand.clone());
        return Ok(format!(
            "{}({}, {}::jsonpath)",
            function, quoted, placeholder
        ));
    }

    // An array column is compared with an array: in order, as PostgreSQL
    // orders arrays, or by what it contains. The array goes over as one
    // parameter in PostgreSQL's own text for one, cast to the column's type --
    // what a write of the same column binds, so an element is read as what the
    // column holds. Text that is not a list is that text already: how a
    // permission written for Hasura spells an array, and what a session
    // variable holding one is.
    if let Some(array_type) = column_type.filter(|pg_type| is_array_type(pg_type)) {
        let mut array = |operand: &serde_json::Value| {
            let text = match operand {
                serde_json::Value::Array(_) => array_literal(operand),
                serde_json::Value::String(text) => text.clone(),
                _ => {
                    return Err(validation_error(format!(
                        "the \"{}\" comparison on \"{}\" takes a list: the column is an array",
                        op, column
                    )))
                }
            };
            values.push(serde_json::Value::String(text));
            *param_idx += 1;
            Ok(format!("${}::{}", *param_idx - 1, array_type))
        };
        let operator = match op {
            "_eq" => Some("="),
            "_neq" => Some("<>"),
            "_gt" => Some(">"),
            "_gte" => Some(">="),
            "_lt" => Some("<"),
            "_lte" => Some("<="),
            "_contains" => Some("@>"),
            "_contained_in" => Some("<@"),
            _ => None,
        };
        if let Some(operator) = operator {
            return Ok(format!("{} {} {}", quoted, operator, array(operand)?));
        }
        if matches!(op, "_in" | "_nin") {
            let arrays = operand.as_array().ok_or_else(|| {
                validation_error(format!(
                    "the \"{}\" comparison on \"{}\" takes a list of lists",
                    op, column
                ))
            })?;
            if arrays.is_empty() {
                return Ok(if op == "_in" { "false" } else { "true" }.to_string());
            }
            let written = arrays
                .iter()
                .map(&mut array)
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(format!(
                "{} {} ({})",
                quoted,
                if op == "_in" { "IN" } else { "NOT IN" },
                written.join(", ")
            ));
        }
    }

    // Comparisons binding exactly one parameter, by the SQL they become.
    let binary = match op {
        "_eq" => Some("="),
        "_neq" => Some("<>"),
        "_gt" => Some(">"),
        "_gte" => Some(">="),
        "_lt" => Some("<"),
        "_lte" => Some("<="),
        "_like" => Some("LIKE"),
        "_nlike" => Some("NOT LIKE"),
        "_ilike" => Some("ILIKE"),
        "_nilike" => Some("NOT ILIKE"),
        "_similar" => Some("SIMILAR TO"),
        "_nsimilar" => Some("NOT SIMILAR TO"),
        "_regex" => Some("~"),
        "_nregex" => Some("!~"),
        "_iregex" => Some("~*"),
        "_niregex" => Some("!~*"),
        "_contains" => Some("@>"),
        "_contained_in" => Some("<@"),
        "_has_key" => Some("?"),
        _ => None,
    };

    if let Some(sql_op) = binary {
        let placeholder = format!("${}", param_idx);
        *param_idx += 1;
        // A containment operand is a whole document, and `"latest"` is one --
        // a JSON string, which is not the same text as `latest`. Binding the
        // bare string answered `invalid input syntax for type json`, so what
        // goes over the wire is the value as it is written in JSON.
        //
        // A document column compared with a document is the same: `meta:
        // {_eq: {kind: "b"}}` went over as text with nothing to say it was
        // more, and `jsonb = text` is no operator.
        let whole_document = matches!(column_type, Some("json" | "jsonb"))
            && matches!(op, "_eq" | "_neq" | "_gt" | "_gte" | "_lt" | "_lte")
            && !operand.is_null();
        values.push(match op {
            _ if whole_document => serde_json::Value::String(operand.to_string()),
            "_contains" | "_contained_in" => match operand {
                serde_json::Value::String(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::Bool(_) => serde_json::Value::String(operand.to_string()),
                other => other.clone(),
            },
            _ => operand.clone(),
        });
        // A bound parameter arrives as text and PostgreSQL infers a type for
        // it from the operator, which works only while the inference is
        // unambiguous. `jsonb @> text` is not an operator at all; and `id =
        // $1` against an integer column answers `operator does not exist:
        // integer = text` the moment the value is one PostgreSQL cannot read
        // as a number -- a null, most obviously, which is how a client asks a
        // question it expects an empty answer to.
        //
        // So the operand says what it is. The containment and key operators
        // name the type the operator needs; everything else names the
        // column's, which is the type it is being compared against.
        let cast = match op {
            _ if whole_document => {
                format!("::{}", column_type.expect("a column of a known type"))
            }
            "_contains" | "_contained_in" => "::jsonb".to_string(),
            "_has_key" => "::text".to_string(),
            // Only where inference would otherwise pick text and be wrong. A
            // cast tells PostgreSQL what the *result* is, and it infers the
            // parameter feeding it as text -- so `$1::int4` bound with a
            // number sends binary int8 bytes into a text parameter and
            // answers `invalid byte sequence for encoding "UTF8"`. A value
            // PostgreSQL can read as a number needs no help; a null is the one
            // that does, because `id = $1` with nothing to infer from is
            // `integer = text`.
            _ if operand.is_null() => match column_type {
                Some(pg_type) => format!("::{}", pg_type),
                None => String::new(),
            },
            // A parameter arrives as `text`, and PostgreSQL then resolves the
            // operator by taking the *column* down to text where it can --
            // which is the wrong operator, and sometimes no operator at all.
            // `citext = text` compares case-sensitively against a
            // case-insensitive column; `uuid = text` does not exist. So a
            // written value names the type it is being compared against.
            //
            // Only what is sent as text: a number bound with a cast is sent as binary into
            // a parameter PostgreSQL has inferred as text, which is the
            // `invalid byte sequence for encoding "UTF8"` this used to answer.
            _ if sent_as_text(operand) => match column_type {
                Some(pg_type) => format!("::{}", pg_type),
                None => String::new(),
            },
            _ => String::new(),
        };
        return Ok(format!("{} {} {}{}", quoted, sql_op, placeholder, cast));
    }

    match op {
        // A null here is not "no": it read as `IS NOT NULL`, a condition
        // nobody wrote.
        "_is_null" => Ok(
            if operand.as_bool().ok_or_else(|| {
                validation_error(format!(
                    "the \"_is_null\" comparison on \"{}\" takes true or false",
                    column
                ))
            })? {
                format!("{} IS NULL", quoted)
            } else {
                format!("{} IS NOT NULL", quoted)
            },
        ),
        "_in" | "_nin" => {
            // One value where a list goes is a list of it, which is what
            // GraphQL says of any list and what a rewritten `_in: "1"` is.
            let one = [operand.clone()];
            let items: &[serde_json::Value] = match operand {
                serde_json::Value::Array(items) => items,
                serde_json::Value::Null | serde_json::Value::Object(_) => {
                    return Err(async_graphql::Error::new(format!(
                        "the \"{}\" comparison on \"{}\" requires a list of values",
                        op, column
                    )))
                }
                _ => &one,
            };
            if items.is_empty() {
                // `IN ()` is not valid SQL. An empty `_in` matches nothing and
                // an empty `_nin` matches everything.
                return Ok(if op == "_in" { "false" } else { "true" }.to_string());
            }
            // A document in a list of them. Hasura writes the list as an
            // array of text, which PostgreSQL does not read as documents, and
            // answers with what PostgreSQL said. Here it was `operator does
            // not exist: jsonb = text`, which is no better an answer and is
            // not the one a client was written against.
            if matches!(column_type, Some("json") | Some("jsonb"))
                && items
                    .iter()
                    .any(|item| !item.is_string() && !item.is_null())
            {
                return Err(coded_error(
                    "data-exception",
                    "invalid input syntax for type json",
                ));
            }
            let mut placeholders = Vec::with_capacity(items.len());
            for item in items {
                // Cast only what is sent as text, for the reason the binary comparisons
                // give: a cast makes PostgreSQL infer the parameter as text.
                let cast = match (sent_as_text(item), column_type) {
                    (true, Some(pg_type)) => format!("::{}", pg_type),
                    _ => String::new(),
                };
                placeholders.push(format!("${}{}", param_idx, cast));
                values.push(item.clone());
                *param_idx += 1;
            }
            Ok(format!(
                "{} {} ({})",
                quoted,
                if op == "_in" { "IN" } else { "NOT IN" },
                placeholders.join(", ")
            ))
        }
        "_has_keys_any" | "_has_keys_all" => {
            let items = operand.as_array().ok_or_else(|| {
                async_graphql::Error::new(format!(
                    "the \"{}\" comparison on \"{}\" requires a list of keys",
                    op, column
                ))
            })?;
            Ok(format!(
                "{} {} {}",
                quoted,
                if op == "_has_keys_any" { "?|" } else { "?&" },
                sql_array(items, "text[]", param_idx, values)
            ))
        }
        other => Err(async_graphql::Error::new(format!(
            "unsupported comparison \"{}\" on \"{}\"",
            other, column
        ))),
    }
}

/// Build an `ORDER BY` clause from the `order_by` argument.
///
/// The argument is a list of single-column objects -- `[{name: asc}, {id:
/// desc}]` -- and the list is ordered, which is why it is a list and not one
/// object with several keys. Column names are checked against the table in the
/// schema cache before being quoted, so a name that is unknown, or crafted to
/// inject SQL, is rejected rather than interpolated. Returns an empty string
/// when no ordering was requested.
///
/// Ordering by a related row reads that row, so `caller`'s permission on its
/// table applies. What the permission compares against is appended to
/// `values`, numbered on from what is already there.
#[allow(clippy::too_many_arguments)] // one parameter per SQL clause
async fn build_order_by_clause(
    ctx: &ResolverContext<'_>,
    schema_cache: &postrust_core::schema_cache::SchemaCacheRef,
    schema_name: &str,
    table_name: &str,
    type_name: &str,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    reference: &str,
    names: &crate::names::NameOverrides,
    caller: crate::role::Caller<'_>,
    values: &mut Vec<serde_json::Value>,
) -> Result<String, async_graphql::Error> {
    let Ok(order_arg) = ctx.args.try_get("order_by") else {
        return Ok(String::new());
    };

    let value = accessor_to_json(&order_arg);
    // A single object is accepted as a one-entry list, which is what a client
    // writing `order_by: {name: asc}` means and what Hasura reads it as.
    let entries: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Array(items) => items.iter().collect(),
        serde_json::Value::Object(_) => vec![&value],
        serde_json::Value::Null => return Ok(String::new()),
        _ => {
            return Err(async_graphql::Error::new(
                "order_by takes an object or a list of them",
            ))
        }
    };
    if entries.is_empty() {
        return Ok(String::new());
    }

    let guard = schema_cache
        .get()
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    let cache = guard
        .as_ref()
        .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    let table = cache
        .get_table(&qi)
        .ok_or_else(|| async_graphql::Error::new(format!("unknown table \"{}\"", table_name)))?;

    let mut terms = Vec::new();
    let mut alias_counter = 0usize;
    let ordering = Ordering {
        cache,
        relationships,
        names,
        caller,
    };
    for entry in entries {
        order_terms_into(
            entry,
            &ordering,
            type_name,
            table,
            reference,
            values,
            &mut alias_counter,
            &mut terms,
        )?;
    }

    if terms.is_empty() {
        return Ok(String::new());
    }
    let terms: Vec<String> = terms
        .into_iter()
        .map(|(expression, direction)| format!("{} {}", expression, direction))
        .collect();
    Ok(format!(" ORDER BY {}", terms.join(", ")))
}

/// What every term of one `order_by` is read against.
struct Ordering<'a> {
    cache: &'a SchemaCache,
    relationships: &'a HashMap<String, Vec<RelationshipField>>,
    names: &'a crate::names::NameOverrides,
    caller: crate::role::Caller<'a>,
}

impl Ordering<'_> {
    /// The caller's select permission on a related table, as ` AND (...)` to
    /// follow the correlation of the subselect that reads it.
    fn permission_sql(
        &self,
        plan: &postrust_core::embed::EmbedPlan,
        target_type: &str,
        alias: &str,
        values: &mut Vec<serde_json::Value>,
        alias_counter: &mut usize,
    ) -> Result<String, async_graphql::Error> {
        let scope = WhereScope::for_alias(
            &plan.foreign_schema,
            &plan.foreign_table,
            alias,
            target_type,
            self.cache,
            self.relationships,
            self.names,
        )
        .for_caller(self.caller);
        let mut param_idx = values.len() + 1;
        Ok(
            related_permission_sql(&scope, &mut param_idx, values, alias_counter)?
                .map(|sql| format!(" AND {}", sql))
                .unwrap_or_default(),
        )
    }
}

/// Collect the `ORDER BY` terms one entry contributes.
///
/// A key whose value is a direction is a column of this table. A key whose
/// value is an object is something the row points at, and ordering by it is a
/// correlated subselect: one related row contributes its column, and many
/// contribute an aggregate. That is the whole difference between the two
/// sides, and PostgreSQL will take a scalar subquery anywhere a column goes.
#[allow(clippy::too_many_arguments)]
fn order_terms_into(
    entry: &serde_json::Value,
    ordering: &Ordering<'_>,
    type_name: &str,
    table: &postrust_core::schema_cache::Table,
    reference: &str,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
    terms: &mut Vec<(String, String)>,
) -> Result<(), async_graphql::Error> {
    let Ordering {
        cache,
        relationships,
        names,
        ..
    } = *ordering;
    let serde_json::Value::Object(map) = entry else {
        return Err(async_graphql::Error::new(
            "each order_by entry is an object mapping a column to a direction",
        ));
    };
    let available: &[RelationshipField] = relationships
        .get(type_name)
        .map(|r| r.as_slice())
        .unwrap_or(&[]);

    for (key, value) in map {
        // A direction given as null is no direction. `order_by: {id:
        // $direction}` with nothing bound for `$direction` is how a client
        // makes an ordering optional without writing the query twice, and the
        // same goes for `{author: $author_order_by}`, which is a whole
        // ordering left out.
        if value.is_null() {
            continue;
        }

        // A direction: this table's own column, or a function of its row.
        if let Some(name) = value.as_str() {
            let sql = crate::input::order_by::direction_sql(name).ok_or_else(|| {
                async_graphql::Error::new(format!(
                    "\"{}\" is not a sort direction; expected one of asc, desc, \
                     asc_nulls_first, asc_nulls_last, desc_nulls_first, desc_nulls_last",
                    name
                ))
            })?;
            let column = table_column_for(names, table, key);
            if table.get_column(column).is_some() {
                terms.push((
                    format!("{}.{}", reference, postrust_sql::escape_ident(column)),
                    sql.to_string(),
                ));
                continue;
            }
            // A computed field is a column as far as ordering is concerned:
            // the row is the argument, and the call is what is sorted on.
            let function = names
                .computed_source(&table.schema, &table.name, key)
                .unwrap_or(key);
            if let Some(definition) = table.get_computed_column(function) {
                terms.push((
                    computed_call(definition, &format!("{}.*", reference), reference),
                    sql.to_string(),
                ));
                continue;
            }
            return Err(async_graphql::Error::new(format!(
                "cannot order by unknown column \"{}\" on \"{}\"",
                key, table.name
            )));
        }

        // An aggregate of the rows that point here.
        if let Some(rel) = key
            .strip_suffix("_aggregate")
            .and_then(|name| available.iter().find(|r| r.name == name && r.is_list))
        {
            aggregate_order_terms(
                value,
                rel,
                ordering,
                reference,
                values,
                alias_counter,
                terms,
            )?;
            continue;
        }

        // A column of the row this one points at.
        if let Some(rel) = available.iter().find(|r| r.name == *key && !r.is_list) {
            let plan = postrust_core::embed::EmbedPlan::resolve(&rel.relationship, cache)
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            if plan.columns.is_empty() {
                return Err(async_graphql::Error::new(format!(
                    "cannot order by \"{}\": it is not reached by a key",
                    key
                )));
            }
            *alias_counter += 1;
            let alias = format!("pgrst_ord_{}", alias_counter);
            let quoted_alias = postrust_sql::escape_ident(&alias);
            let correlation = plan
                .columns
                .iter()
                .map(|(local, foreign)| {
                    format!(
                        "{} = {}.{}",
                        format_args!("{}.{}", reference, postrust_sql::escape_ident(local)),
                        quoted_alias,
                        postrust_sql::escape_ident(foreign)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND ");

            let target_qi = postrust_core::api_request::QualifiedIdentifier::new(
                &plan.foreign_schema,
                &plan.foreign_table,
            );
            let Some(target) = cache.get_table(&target_qi) else {
                return Err(async_graphql::Error::new(format!(
                    "unknown table \"{}\"",
                    plan.foreign_table
                )));
            };

            // The related row's own terms, then wrapped one at a time: a
            // subquery yields one value, so each term is its own subselect.
            let mut nested = Vec::new();
            order_terms_into(
                value,
                ordering,
                &rel.target_type,
                target,
                &quoted_alias,
                values,
                alias_counter,
                &mut nested,
            )?;
            // Nothing to read, so nothing to bind: a parameter no term names
            // is one PostgreSQL refuses.
            if nested.is_empty() {
                continue;
            }
            // A related row the caller may not read sorts as one that is not
            // there. Written into every term under the same placeholders.
            let permission =
                ordering.permission_sql(&plan, &rel.target_type, &alias, values, alias_counter)?;
            for (expression, direction) in nested {
                terms.push((
                    format!(
                        "(SELECT {} FROM {}.{} AS {} WHERE {}{})",
                        expression,
                        postrust_sql::escape_ident(&plan.foreign_schema),
                        postrust_sql::escape_ident(&plan.foreign_table),
                        quoted_alias,
                        correlation,
                        permission
                    ),
                    direction,
                ));
            }
            continue;
        }

        return Err(async_graphql::Error::new(format!(
            "cannot order by \"{}\" on \"{}\"",
            key, table.name
        )));
    }
    Ok(())
}

/// The `ORDER BY` terms for an aggregate of a row's children.
fn aggregate_order_terms(
    value: &serde_json::Value,
    rel: &RelationshipField,
    ordering: &Ordering<'_>,
    reference: &str,
    values: &mut Vec<serde_json::Value>,
    alias_counter: &mut usize,
    terms: &mut Vec<(String, String)>,
) -> Result<(), async_graphql::Error> {
    let cache = ordering.cache;
    let serde_json::Value::Object(spec) = value else {
        return Err(async_graphql::Error::new(
            "ordering by an aggregate takes an object, such as {count: desc}",
        ));
    };
    let plan = postrust_core::embed::EmbedPlan::resolve(&rel.relationship, cache)
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    if plan.columns.is_empty() && plan.function.is_none() {
        return Err(async_graphql::Error::new(format!(
            "cannot order by an aggregate of \"{}\": it is not reached by a key",
            rel.name
        )));
    }
    // A computed relationship whose function takes more than the row cannot be
    // ordered by here: there is nowhere in `order_by` to write the arguments.
    if plan.function.is_some() && !rel.arguments.is_empty() {
        return Err(async_graphql::Error::new(format!(
            "cannot order by an aggregate of \"{}\": it takes arguments, and an \
             ordering has nowhere to write them",
            rel.name
        )));
    }

    *alias_counter += 1;
    let plain_alias = format!("pgrst_ord_{}", alias_counter);
    let alias = postrust_sql::escape_ident(&plain_alias);
    // A computed relationship is correlated by argument -- the function takes
    // the parent row -- where a key relationship is correlated by columns.
    let (source, correlation) = match &plan.function {
        Some(function) => (
            computed_relationship_call(cache, &plan, function, reference),
            "true".to_string(),
        ),
        None => (
            format!(
                "{}.{}",
                postrust_sql::escape_ident(&plan.foreign_schema),
                postrust_sql::escape_ident(&plan.foreign_table)
            ),
            plan.columns
                .iter()
                .map(|(local, foreign)| {
                    format!(
                        "{}.{} = {}.{}",
                        reference,
                        postrust_sql::escape_ident(local),
                        alias,
                        postrust_sql::escape_ident(foreign)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND "),
        ),
    };

    // `{count: desc}` is one term; `{max: {id: desc}}` is one per column.
    let mut wanted: Vec<(String, String)> = Vec::new();
    for (function, argument) in spec {
        // A direction given as null is no direction, as everywhere else an
        // ordering is read.
        if argument.is_null() {
            continue;
        }
        if function == "count" {
            let name = argument.as_str().unwrap_or_default();
            let Some(direction) = crate::input::order_by::direction_sql(name) else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" is not a sort direction",
                    name
                )));
            };
            wanted.push(("count(*)".to_string(), direction.to_string()));
            continue;
        }
        let serde_json::Value::Object(columns) = argument else {
            continue;
        };
        for (column, direction) in columns {
            if direction.is_null() {
                continue;
            }
            let name = direction.as_str().unwrap_or_default();
            let Some(direction) = crate::input::order_by::direction_sql(name) else {
                return Err(async_graphql::Error::new(format!(
                    "\"{}\" is not a sort direction",
                    name
                )));
            };
            // The function comes from the generated input, not from the
            // request: a client can only name one that was offered.
            wanted.push((
                format!(
                    "{}({}.{})",
                    function,
                    alias,
                    postrust_sql::escape_ident(column)
                ),
                direction.to_string(),
            ));
        }
    }

    if wanted.is_empty() {
        return Ok(());
    }
    let permission =
        ordering.permission_sql(&plan, &rel.target_type, &plain_alias, values, alias_counter)?;
    for (expression, direction) in wanted {
        terms.push((
            format!(
                "(SELECT {} FROM {} AS {} WHERE {}{})",
                expression, source, alias, correlation, permission
            ),
            direction,
        ));
    }
    Ok(())
}

/// The `DISTINCT ON (...)` prefix, and the ordering that has to go with it.
///
/// PostgreSQL keeps the first row of each DISTINCT ON group in the query's own
/// order, and picks arbitrarily where the ordering does not begin with the
/// distinct columns -- so which row survives would depend on the plan. Hasura
/// refuses that query rather than answering it, and so does this: prepending
/// the distinct columns instead produced an answer, and a wrong one, since
/// `ORDER BY "department", "department" DESC` is decided by its first term and
/// sorts ascending. Where nothing was ordered at all there is nothing to
/// disagree with, so the distinct columns become the ordering.
///
/// `written` is the ordering as its comma-separated terms, without the
/// keyword; the answer is in the same spelling.
fn distinct_on_clause(
    distinct_on: &[String],
    written: Option<&str>,
) -> Result<(String, Option<String>), async_graphql::Error> {
    if distinct_on.is_empty() {
        return Ok((String::new(), written.map(str::to_string)));
    }
    let terms: Vec<&str> = written
        .map(|written| written.split(", ").collect())
        .unwrap_or_default();
    // Terms are qualified and the distinct columns may not be, so they are
    // compared by the name itself.
    let column_of = |term: &str| {
        let expression = term.split_whitespace().next().unwrap_or(term);
        expression
            .rsplit_once('.')
            .map(|(_, name)| name)
            .unwrap_or(expression)
            .to_string()
    };
    let leading: Vec<String> = terms
        .iter()
        .take(distinct_on.len())
        .map(|term| column_of(term))
        .collect();
    if !terms.is_empty()
        && (leading.len() != distinct_on.len()
            || distinct_on
                .iter()
                .any(|column| !leading.contains(&column_of(column))))
    {
        return Err(validation_error(
            "\"distinct_on\" columns must match initial \"order_by\" columns",
        ));
    }
    let order = match terms.is_empty() {
        true => Some(distinct_on.join(", ")),
        false => written.map(str::to_string),
    };
    Ok((format!("DISTINCT ON ({}) ", distinct_on.join(", ")), order))
}

/// Build the `DISTINCT ON (...)` prefix from the `distinct_on` argument.
///
/// PostgreSQL requires the leftmost `ORDER BY` terms to match the distinct
/// columns, and picks an arbitrary surviving row otherwise. The caller
/// prepends these terms to whatever ordering was asked for rather than
/// replacing it, so `distinct_on: [name]` with `order_by: [{id: desc}]` keeps
/// the highest id per name instead of an unpredictable one.
async fn build_distinct_on(
    ctx: &ResolverContext<'_>,
    schema_cache: &postrust_core::schema_cache::SchemaCacheRef,
    schema_name: &str,
    table_name: &str,
    names: &crate::names::NameOverrides,
) -> Result<Vec<String>, async_graphql::Error> {
    let Ok(arg) = ctx.args.try_get("distinct_on") else {
        return Ok(Vec::new());
    };
    let value = accessor_to_json(&arg);
    let requested: Vec<String> = match &value {
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|i| i.as_str().map(|s| s.to_string()))
            .collect(),
        serde_json::Value::String(one) => vec![one.clone()],
        _ => Vec::new(),
    };
    if requested.is_empty() {
        return Ok(Vec::new());
    }

    let guard = schema_cache
        .get()
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    let cache = guard
        .as_ref()
        .ok_or_else(|| async_graphql::Error::new("schema cache is not loaded"))?;
    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    let table = cache
        .get_table(&qi)
        .ok_or_else(|| async_graphql::Error::new(format!("unknown table \"{}\"", table_name)))?;

    let mut quoted = Vec::with_capacity(requested.len());
    for field in requested {
        let name = table_column_for(names, table, &field).to_string();
        if table.get_column(&name).is_none() {
            return Err(async_graphql::Error::new(format!(
                "cannot take distinct on unknown column \"{}\" of \"{}\"",
                field, table_name
            )));
        }
        quoted.push(postrust_sql::escape_ident(&name));
    }
    Ok(quoted)
}

/// Build the SELECT-list expressions that embed relationships in one query.
///
/// The GraphQL mirror of the REST builder: each requested relationship becomes a
/// correlated subselect yielding JSON, so the whole selection comes back from
/// the parent query instead of one query per relationship per level.
/// The SELECT-list entries for any computed columns the selection asks for.
///
/// A computed column is a function of one argument of the table's own row
/// type, so it is not in `*` and has to be named. PostgreSQL's functional
/// notation reads `upper_name(author.*)` and `author.upper_name` as the same
/// call; the explicit form is written here because it says which function is
/// being called.
#[allow(clippy::too_many_arguments)] // the fields, their source, and the binding state
fn computed_projections<'a>(
    table: &postrust_core::schema_cache::Table,
    fields: impl IntoIterator<Item = SelectionField<'a>>,
    row_reference: &str,
    names: &crate::names::NameOverrides,
    schema_cache: &SchemaCache,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<Vec<String>, async_graphql::Error> {
    let mut projections = Vec::new();
    for field in fields {
        let name = field.name();
        // A real column wins, and the projection already carries it -- under
        // this name, whether or not that is the column's own.
        if table
            .get_column(table_column_for(names, table, name))
            .is_some()
        {
            continue;
        }
        // The field may be exposed under a name that was given rather than
        // the function's own, so the call is looked up from either side.
        let function = names
            .computed_source(&table.schema, &table.name, name)
            .unwrap_or(name);
        let Some(computed) = table.get_computed_column(function) else {
            continue;
        };
        let arguments = crate::schema::computed_caller_arguments(computed, schema_cache);
        let given = match arguments.is_empty() {
            true => None,
            false => embed_arguments(field).remove("args"),
        };
        projections.push(format!(
            "{} AS {}",
            computed_column_call(
                computed,
                row_reference,
                name,
                &arguments,
                given.as_ref(),
                param_idx,
                values,
            )?,
            postrust_sql::escape_ident(name)
        ));
    }
    Ok(projections)
}

/// The call behind a computed field, including whatever the caller passed.
///
/// The ordinary case is a function of the row alone, which is written
/// positionally: that is the call REST writes, and the one a client that never
/// heard of `args` is asking for. Anything else has to be written by name --
/// the row is then not the only parameter and may not be the first -- so the
/// row, the session where the function asks for one, and each argument the
/// caller gave are all named.
fn computed_column_call(
    computed: &postrust_core::schema_cache::ComputedColumn,
    row: &str,
    field_name: &str,
    arguments: &[(String, String, bool)],
    given: Option<&serde_json::Value>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<String, async_graphql::Error> {
    if arguments.is_empty() {
        return Ok(computed_call(computed, row, row));
    }
    let Some(row_argument) = &computed.row_argument else {
        return Ok(computed_call(computed, row, row));
    };
    let function = format!(
        "{}.{}",
        postrust_sql::escape_ident(&computed.function.schema),
        postrust_sql::escape_ident(&computed.function.name)
    );
    let mut passed = vec![format!(
        "{} => {}",
        postrust_sql::escape_ident(row_argument),
        row
    )];
    if let Some(session) = &computed.session_argument {
        passed.push(format!(
            "{} => {}",
            postrust_sql::escape_ident(session),
            SESSION_ARGUMENT
        ));
    }
    for (name, pg_type, required) in arguments {
        match given.and_then(|given| given.get(name)) {
            None if *required => {
                return Err(async_graphql::Error::new(format!(
                    "{} needs the argument \"{}\"",
                    field_name, name
                )))
            }
            // Left out is left out, so the function's own default applies.
            None => continue,
            Some(value) => {
                passed.push(format!(
                    "{} => ${}::{}",
                    postrust_sql::escape_ident(name),
                    param_idx,
                    pg_type
                ));
                *param_idx += 1;
                values.push(value.clone());
            }
        }
    }
    Ok(format!("{}({})", function, passed.join(", ")))
}

/// The `count(...)` a selection asked for.
///
/// `count` alone is `count(*)`, which counts rows. `count(columns: [a])` is
/// `count("a")`, which counts the rows where `a` is not null -- a different
/// number, and the one the client asked for. `distinct: true` counts the
/// distinct values among them, and several columns are counted as the row
/// they make, which is how PostgreSQL counts more than one thing at once.
///
/// The column names come from the generated enum, so a selection can only
/// name a column the table has; what it may not know is the column's own name
/// where the schema exposes it under another.
fn count_expression(
    field: async_graphql::SelectionField<'_>,
    table: (&str, &str),
    alias: Option<&str>,
    names: &crate::names::NameOverrides,
) -> String {
    let arguments = embed_arguments(field);
    let requested = match arguments.get("columns") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .collect::<Vec<_>>(),
        Some(serde_json::Value::String(one)) => vec![one.as_str()],
        _ => Vec::new(),
    };
    if requested.is_empty() {
        return "count(*)".to_string();
    }
    let columns: Vec<String> = requested
        .into_iter()
        .map(|column| {
            let (schema, name) = table;
            let source = column_for(names, schema, name, column);
            match alias {
                Some(alias) => format!(
                    "{}.{}",
                    postrust_sql::escape_ident(alias),
                    postrust_sql::escape_ident(source)
                ),
                None => postrust_sql::escape_ident(source),
            }
        })
        .collect();
    // One column counts itself; several count the row they make, since
    // `count(a, b)` is not a call PostgreSQL has.
    let counted = match columns.len() {
        1 => columns.into_iter().next().unwrap_or_default(),
        _ => format!("({})", columns.join(", ")),
    };
    let distinct = matches!(
        arguments.get("distinct"),
        Some(serde_json::Value::Bool(true))
    );
    match distinct {
        true => format!("count(DISTINCT {})", counted),
        false => format!("count({})", counted),
    }
}

/// The SELECT list for a nested aggregate.
///
/// `articles_aggregate { aggregate { count } nodes { title } }` becomes one
/// row per parent, correlated the way any embed is. Both halves are aggregates
/// over the same correlated set, so they go in one select list rather than two
/// queries -- `count(*)` and `json_agg(...)` read the same rows.
#[allow(clippy::too_many_arguments)] // the recursion carries its whole context
fn nested_aggregate_select(
    caller: &crate::role::Caller<'_>,
    selections: &[async_graphql::SelectionField<'_>],
    child_alias: &str,
    schema_cache: &SchemaCache,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    target_type: &str,
    child_table: Option<&postrust_core::schema_cache::Table>,
    max_rows: Option<i64>,
    alias_counter: &mut usize,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    names: &crate::names::NameOverrides,
) -> Result<String, async_graphql::Error> {
    use crate::schema::aggregate as agg;

    let mut parts: Vec<String> = Vec::new();

    // Written more than once -- by two fragments, or under two aliases -- each
    // half is still one object in the answer, read under every name it was
    // given, so it is built once from everything asked of it.
    let halves = |name: &'static str| {
        let written: Vec<_> = selections
            .iter()
            .flat_map(|selection| selection.selection_set())
            .filter(|child| child.name() == name)
            .collect();
        (name, written)
    };
    for (half, written) in [halves("aggregate"), halves("nodes")] {
        if written.is_empty() {
            continue;
        }
        let asked = || written.iter().flat_map(|child| child.selection_set());
        match half {
            "aggregate" => {
                let of_table = child_table
                    .map(|table| (table.schema.as_str(), table.name.as_str()))
                    .unwrap_or(("", ""));
                // Each `count` is answered under the name it was asked for,
                // since two of them may count different things. Every other
                // aggregate is one object read under however many names, so
                // its columns are the union of what all of them named.
                let mut counts: Vec<(String, String)> = Vec::new();
                let mut wanted: BTreeMap<&str, Vec<String>> = BTreeMap::new();
                for function in asked() {
                    if function.name() == "count" {
                        counts.push((
                            function.alias().unwrap_or("count").to_string(),
                            count_expression(function, of_table, Some(child_alias), names),
                        ));
                        continue;
                    }
                    let sql_function = agg::NUMERIC_AGGREGATES
                        .iter()
                        .chain(agg::ORDERED_AGGREGATES.iter())
                        .find(|(name, _)| *name == function.name())
                        .map(|(name, _)| *name);
                    let Some(sql_function) = sql_function else {
                        continue;
                    };
                    let columns = wanted.entry(sql_function).or_default();
                    for column in function.selection_set() {
                        let name = column.name().to_string();
                        // Answered by the schema, not a column.
                        if name != "__typename" && !columns.contains(&name) {
                            columns.push(name);
                        }
                    }
                }
                // Answered whether or not it was asked for, for the reason
                // the root aggregate answers it.
                let mut fields = match counts.iter().any(|(key, _)| key == "count") {
                    true => Vec::new(),
                    false => vec!["'count', count(*)".to_string()],
                };
                for (key, expression) in &counts {
                    fields.push(format!(
                        "{}, {}",
                        postrust_sql::quote_literal(key),
                        expression
                    ));
                }
                for (sql_function, named) in &wanted {
                    let columns: Vec<String> = named
                        .iter()
                        .map(|column| {
                            let source = child_table
                                .map(|table| table_column_for(names, table, column))
                                .unwrap_or(column.as_str());
                            format!(
                                "{}, {}({}.{})",
                                postrust_sql::quote_literal(column),
                                sql_function,
                                postrust_sql::escape_ident(child_alias),
                                postrust_sql::escape_ident(source)
                            )
                        })
                        .collect();
                    // Pushed even when empty, as at the root: `max { __typename }`
                    // is an object with nothing in it, not a null.
                    fields.push(format!(
                        "'{}', json_build_object({})",
                        sql_function,
                        columns.join(", ")
                    ));
                }
                parts.push(format!(
                    "json_build_object({}) AS {}",
                    fields.join(", "),
                    postrust_sql::escape_ident("aggregate")
                ));
            }
            // `nodes` under an aggregate is a rows selection like any other:
            // what it names may be a column, a computed field, or a
            // relationship of its own, and the last of those is a further
            // correlated subselect rather than a column of this one.
            "nodes" => {
                let embeds = build_embed_expressions(
                    caller,
                    schema_cache,
                    relationships,
                    target_type,
                    child_alias,
                    asked().collect::<Vec<_>>(),
                    max_rows,
                    alias_counter,
                    param_idx,
                    values,
                    names,
                )?;
                let mut columns: Vec<String> = Vec::new();
                let mut named: HashSet<&str> = HashSet::new();
                // Whether something was asked for that is neither a column
                // nor computed from the row: a field an extension added,
                // which is answered from columns it does not name here.
                let mut whole_row = false;
                for column in asked() {
                    let name = column.name();
                    if name == "__typename"
                        || embeds.iter().any(|(key, _)| embed_field(key) == name)
                    {
                        continue;
                    }
                    if child_table.is_some_and(|table| {
                        let source = table_column_for(names, table, name);
                        table.get_column(source).is_none()
                            && table
                                .get_computed_column(
                                    names
                                        .computed_source(&table.schema, &table.name, name)
                                        .unwrap_or(name),
                                )
                                .is_none()
                    }) {
                        whole_row = true;
                        continue;
                    }
                    if !named.insert(name) {
                        continue;
                    }
                    columns.push(format!(
                        "{}, {}",
                        postrust_sql::quote_literal(name),
                        column_expression(child_table, child_alias, name, names)
                    ));
                }
                if let (true, Some(table)) = (whole_row, child_table) {
                    for column in readable_columns(table, names) {
                        let exposed = names
                            .column(&table.schema, &table.name, &column.name)
                            .unwrap_or(&column.name);
                        if named.insert(exposed) {
                            columns.push(format!(
                                "{}, {}.{}",
                                postrust_sql::quote_literal(exposed),
                                postrust_sql::escape_ident(child_alias),
                                postrust_sql::escape_ident(&column.name)
                            ));
                        }
                    }
                }
                for (field, expression) in &embeds {
                    columns.push(format!(
                        "{}, {}",
                        postrust_sql::quote_literal(field),
                        expression
                    ));
                }
                let row = if columns.is_empty() {
                    format!("row_to_json({})", postrust_sql::escape_ident(child_alias))
                } else {
                    format!("json_build_object({})", columns.join(", "))
                };
                parts.push(format!(
                    "COALESCE(json_agg({}), '[]'::json) AS {}",
                    row,
                    postrust_sql::escape_ident("nodes")
                ));
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        // A selection of nothing but `__typename`. One row, no columns, is not
        // valid SQL; a count nobody reads is.
        parts.push("count(*) AS pgrst_empty".to_string());
    }
    Ok(parts.join(", "))
}

/// How one named field of a row is read, given the alias the row goes by.
///
/// A column is itself; a computed field is the call that produces it. Which of
/// the two a name is depends on the table, so this is the one place that asks.
fn column_expression(
    table: Option<&postrust_core::schema_cache::Table>,
    alias: &str,
    name: &str,
    names: &crate::names::NameOverrides,
) -> String {
    let column = table
        .map(|t| table_column_for(names, t, name))
        .unwrap_or(name);
    let plain = format!(
        "{}.{}",
        postrust_sql::escape_ident(alias),
        postrust_sql::escape_ident(column)
    );
    let computed = table
        .filter(|t| t.get_column(column).is_none())
        .and_then(|t| {
            let function = names
                .computed_source(&t.schema, &t.name, name)
                .unwrap_or(name);
            t.get_computed_column(function)
        });
    match computed {
        Some(definition) => computed_call(
            definition,
            &format!("{}.*", postrust_sql::escape_ident(alias)),
            &postrust_sql::escape_ident(alias),
        ),
        None => plain,
    }
}

/// Render `order_by` terms against a table, qualified with an alias.
///
/// The root field's ordering reads its argument from the resolver context and
/// needs the schema cache asynchronously; an embed already holds both, so this
/// takes the value directly. Columns are checked against the table before they
/// are quoted, so an unknown or crafted name is refused rather than
/// interpolated.
fn order_terms(
    order: &serde_json::Value,
    schema_cache: &SchemaCache,
    schema_name: &str,
    table_name: &str,
    alias: &str,
    names: &crate::names::NameOverrides,
) -> Result<Option<String>, async_graphql::Error> {
    let entries: Vec<&serde_json::Value> = match order {
        serde_json::Value::Array(items) => items.iter().collect(),
        serde_json::Value::Object(_) => vec![order],
        _ => return Ok(None),
    };

    let qi = postrust_core::api_request::QualifiedIdentifier::new(schema_name, table_name);
    let table = schema_cache
        .get_table(&qi)
        .ok_or_else(|| async_graphql::Error::new(format!("unknown table \"{}\"", table_name)))?;

    let mut terms = Vec::new();
    for entry in entries {
        let serde_json::Value::Object(map) = entry else {
            continue;
        };
        for (field, direction) in map {
            // A direction given as null is no direction, as at the root.
            if direction.is_null() {
                continue;
            }
            let column = table_column_for(names, table, field);
            if table.get_column(column).is_none() {
                return Err(async_graphql::Error::new(format!(
                    "cannot order by unknown column \"{}\" on \"{}\"",
                    field, table_name
                )));
            }
            let name = direction.as_str().unwrap_or_default();
            let sql = crate::input::order_by::direction_sql(name).ok_or_else(|| {
                async_graphql::Error::new(format!("\"{}\" is not a sort direction", name))
            })?;
            terms.push(format!(
                "{}.{} {}",
                postrust_sql::escape_ident(alias),
                postrust_sql::escape_ident(column),
                sql
            ));
        }
    }

    Ok(if terms.is_empty() {
        None
    } else {
        Some(terms.join(", "))
    })
}

/// Whether a to-one relationship always has a row at the other end.
///
/// It does when this row's own key columns cannot be null: a foreign key
/// guarantees a matching row for every value, so a `NOT NULL` key is a
/// relationship that cannot be absent, and the field is non-null. A client
/// generating types then gets `author` rather than `author | null`, which is
/// what the schema actually promises.
///
/// Only where a foreign key says so. A computed relationship is a function
/// call, and a one-to-one reached through the *child's* key is a row that may
/// simply not exist.
fn always_present(rel: &RelationshipField, table: &postrust_core::schema_cache::Table) -> bool {
    use postrust_core::schema_cache::{Cardinality, Relationship};
    let Relationship::ForeignKey { cardinality, .. } = &rel.relationship else {
        return false;
    };
    match cardinality {
        Cardinality::M2O { .. } => {}
        Cardinality::O2O {
            is_parent: false, ..
        } => {}
        _ => return false,
    }
    let columns = cardinality.columns();
    !columns.is_empty()
        && columns.iter().all(|(local, _)| {
            table
                .get_column(local)
                .is_some_and(|column| !column.nullable)
        })
}

/// Whether the row at the other end of a relationship carries the key.
///
/// If it does, this row is written first and its key is pushed down; if this
/// row's own column carries it, the other row is written first and its key is
/// read back. Cardinality alone does not answer it: a one-to-one is one row in
/// either direction, and which side holds the foreign key is the whole
/// difference between the two orders.
fn child_holds_the_key(relationship: &postrust_core::schema_cache::Relationship) -> bool {
    use postrust_core::schema_cache::{Cardinality, Relationship};
    match relationship {
        Relationship::ForeignKey { cardinality, .. } => match cardinality {
            Cardinality::M2O { .. } => false,
            Cardinality::O2O { is_parent, .. } => *is_parent,
            _ => true,
        },
        Relationship::Computed { .. } => true,
    }
}

/// A computed relationship's function, called on a parent row with nothing
/// from the client: what a `where`, an aggregate predicate and an ordering all
/// read.
///
/// The session is handed over wherever the function asks for one, as it is
/// when the relationship is selected. Left out, a function whose session
/// parameter has no default cannot be called at all, and one that has a
/// default would answer for nobody in particular.
fn computed_relationship_call(
    cache: &SchemaCache,
    plan: &postrust_core::embed::EmbedPlan,
    function: &postrust_core::api_request::QualifiedIdentifier,
    row: &str,
) -> String {
    let session = plan.row_argument.as_ref().and_then(|row_argument| {
        computed_session_argument(cache, function).map(|session| (row_argument, session))
    });
    let arguments = match session {
        Some((row_argument, session)) => format!(
            "{} => {}, {} => {}",
            postrust_sql::escape_ident(row_argument),
            row,
            postrust_sql::escape_ident(&session),
            SESSION_ARGUMENT
        ),
        None => row.to_string(),
    };
    format!(
        "{}.{}({})",
        postrust_sql::escape_ident(&function.schema),
        postrust_sql::escape_ident(&function.name),
        arguments
    )
}

/// The name of a function's session parameter, if it has one.
fn computed_session_argument(
    cache: &SchemaCache,
    function: &postrust_core::api_request::QualifiedIdentifier,
) -> Option<String> {
    cache
        .routines
        .get(function)
        .into_iter()
        .flatten()
        .find(|routine| routine.name == function.name)?
        .params
        .iter()
        .find(|param| crate::schema::is_session_argument(param))
        .map(|param| param.name.clone())
}

/// The name of the input holding a computed relationship's own arguments.
fn computed_args_type_name(type_name: &str, field: &str) -> String {
    format!("{}_{}_args", type_name, field)
}

/// The argument list a computed relationship's function is called with.
///
/// `None` where the parent row is the only thing it takes -- the ordinary case,
/// and the positional call the REST surface writes. Anything else is written by
/// name: the row, the session where the function asks for one, and whatever the
/// client put under `args`.
fn computed_arguments(
    relationship: &RelationshipField,
    plan: &postrust_core::embed::EmbedPlan,
    parent_row: &str,
    given: Option<&serde_json::Value>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    schema_cache: &SchemaCache,
) -> Result<Option<String>, async_graphql::Error> {
    let (Some(function), Some(row_argument)) = (&plan.function, &plan.row_argument) else {
        return Ok(None);
    };
    let session = schema_cache
        .routines
        .get(function)
        .into_iter()
        .flatten()
        .find(|routine| routine.name == function.name)
        .and_then(|routine| {
            routine
                .params
                .iter()
                .find(|param| crate::schema::is_session_argument(param))
                .map(|param| param.name.clone())
        });
    if relationship.arguments.is_empty() && session.is_none() {
        return Ok(None);
    }

    let mut passed = vec![format!(
        "{} => {}",
        postrust_sql::escape_ident(row_argument),
        parent_row
    )];
    if let Some(session) = session {
        passed.push(format!(
            "{} => {}",
            postrust_sql::escape_ident(&session),
            SESSION_ARGUMENT
        ));
    }
    for (name, pg_type, required) in &relationship.arguments {
        match given.and_then(|given| given.get(name)) {
            None if *required => {
                return Err(async_graphql::Error::new(format!(
                    "{} needs the argument \"{}\"",
                    relationship.name, name
                )))
            }
            // Left out is left out, so the function's own default applies.
            None => continue,
            Some(value) => {
                passed.push(format!(
                    "{} => ${}::{}",
                    postrust_sql::escape_ident(name),
                    param_idx,
                    pg_type
                ));
                *param_idx += 1;
                values.push(value.clone());
            }
        }
    }
    Ok(Some(passed.join(", ")))
}

/// The arguments written on an embedded field, as JSON.
fn embed_arguments(field: async_graphql::SelectionField<'_>) -> HashMap<String, serde_json::Value> {
    field
        .arguments()
        .map(|args| {
            args.into_iter()
                .map(|(name, value)| {
                    (
                        name.to_string(),
                        plain_numbers(value.into_json().unwrap_or(serde_json::Value::Null)),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What an embed's arguments narrow its child rows to: a `DISTINCT ON`
/// prefix, a predicate, an ordering, a limit and an offset, in the order the
/// SQL takes them.
type Narrowing = (String, Option<String>, Option<String>, Option<i64>, i64);

/// What an embed's arguments narrow its child rows to.
///
/// A list and an aggregate of that same list take the same four arguments and
/// mean the same thing by them; only what is done with the surviving rows
/// differs, so the reading of the arguments is shared.
#[allow(clippy::too_many_arguments)] // one parameter per SQL clause, plus the binding state
fn embed_narrowing(
    arguments: &HashMap<String, serde_json::Value>,
    plan: &postrust_core::embed::EmbedPlan,
    schema_cache: &SchemaCache,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    target_type: &str,
    child_alias: &str,
    max_rows: Option<i64>,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    names: &crate::names::NameOverrides,
    caller: &crate::role::Caller<'_>,
) -> Result<Narrowing, async_graphql::Error> {
    // The child's own permission, which is the whole reason an embed is a
    // place this has to be applied: `author { articles { ... } }` reads two
    // tables, and the rule on the second is not the rule on the first.
    let permission =
        permission_predicate(caller, names, &plan.foreign_schema, &plan.foreign_table)?;
    let requested = arguments.get("where").filter(|v| !v.is_null()).cloned();
    let child_where = match and_predicates(requested, permission)? {
        Some(expression) => {
            let child_scope = WhereScope::for_alias(
                &plan.foreign_schema,
                &plan.foreign_table,
                child_alias,
                target_type,
                schema_cache,
                relationships,
                names,
            )
            .for_caller(*caller);
            let mut nested_alias = 0usize;
            build_condition(
                &expression,
                &child_scope,
                param_idx,
                values,
                &mut nested_alias,
            )?
        }
        None => None,
    };

    let child_order = match arguments.get("order_by") {
        Some(order) if !order.is_null() => order_terms(
            order,
            schema_cache,
            &plan.foreign_schema,
            &plan.foreign_table,
            child_alias,
            names,
        )?,
        _ => None,
    };

    // A limit written on the embed is what the client asked for; the
    // configured ceiling still applies as an upper bound, the same way it
    // does at the top level -- and so does the child's own permission, which
    // bounds rows per parent here rather than per query.
    let ceiling = match (
        max_rows,
        crate::role::read_limit(caller, names, &plan.foreign_schema, &plan.foreign_table),
    ) {
        (Some(configured), Some(granted)) => Some(configured.min(granted)),
        (only, None) | (None, only) => only,
    };
    let child_limit = match arguments.get("limit").and_then(|v| v.as_i64()) {
        Some(requested) => match ceiling {
            Some(ceiling) => Some(requested.min(ceiling)),
            None => Some(requested),
        },
        None => ceiling,
    };
    let child_offset = arguments
        .get("offset")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    // `author { articles(distinct_on: [title], order_by: {title: asc}) }` --
    // one article per title, the same question the root field answers and
    // under the same rule about what may be ordered by.
    let requested = match arguments.get("distinct_on") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .collect::<Vec<_>>(),
        Some(serde_json::Value::String(one)) => vec![one.as_str()],
        _ => Vec::new(),
    };
    let mut distinct_on = Vec::with_capacity(requested.len());
    if !requested.is_empty() {
        let qi = postrust_core::api_request::QualifiedIdentifier::new(
            &plan.foreign_schema,
            &plan.foreign_table,
        );
        let table = schema_cache.get_table(&qi).ok_or_else(|| {
            async_graphql::Error::new(format!("unknown table \"{}\"", plan.foreign_table))
        })?;
        for field in requested {
            let column = table_column_for(names, table, field).to_string();
            if table.get_column(&column).is_none() {
                return Err(async_graphql::Error::new(format!(
                    "cannot take distinct on unknown column \"{}\" of \"{}\"",
                    field, plan.foreign_table
                )));
            }
            distinct_on.push(format!(
                "{}.{}",
                postrust_sql::escape_ident(child_alias),
                postrust_sql::escape_ident(&column)
            ));
        }
    }
    let (distinct, child_order) = distinct_on_clause(&distinct_on, child_order.as_deref())?;

    Ok((
        distinct,
        child_where,
        child_order,
        child_limit,
        child_offset,
    ))
}

#[allow(clippy::too_many_arguments)] // one parameter per SQL clause, plus the binding state
fn build_embed_expressions<'a>(
    caller: &crate::role::Caller<'_>,
    schema_cache: &SchemaCache,
    relationships: &HashMap<String, Vec<RelationshipField>>,
    type_name: &str,
    parent_alias: &str,
    fields: impl IntoIterator<Item = SelectionField<'a>>,
    max_rows: Option<i64>,
    alias_counter: &mut usize,
    param_idx: &mut usize,
    values: &mut Vec<serde_json::Value>,
    names: &crate::names::NameOverrides,
) -> Result<Vec<(String, String)>, async_graphql::Error> {
    let Some(available) = relationships.get(type_name) else {
        return Ok(Vec::new());
    };

    let mut expressions = Vec::new();

    // The same field under the same key, written twice, is one reading whose
    // selections add up: two fragments that each name `books` with fields of
    // their own. They are answered by one expression over all of them.
    let mut readings: Vec<(String, Vec<SelectionField<'a>>)> = Vec::new();
    for field in fields {
        let key = embed_key(field.name(), field.alias());
        match readings.iter_mut().find(|(known, _)| *known == key) {
            Some((_, same)) => same.push(field),
            None => readings.push((key, vec![field])),
        }
    }

    for (key, same) in readings {
        // What narrows the rows is the same on each, or the document would not
        // have been valid; the first speaks for all of them.
        let field = same[0];
        let selected = || same.iter().flat_map(|field| field.selection_set());
        // `<relationship>_aggregate` is the same embed with an aggregate
        // select list, so it is resolved here rather than by a resolver of its
        // own -- the correlation is what makes it a per-parent answer.
        let aggregate_of = field
            .name()
            .strip_suffix("_aggregate")
            .and_then(|name| available.iter().find(|r| r.name == name && r.is_list));

        if let Some(rel) = aggregate_of {
            let plan = postrust_core::embed::EmbedPlan::resolve(&rel.relationship, schema_cache)
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            *alias_counter += 1;
            let child_alias = format!("a{}", alias_counter);

            // The same narrowing an embedded list takes. `where` here decides
            // which rows are counted, not which are returned, so it goes on the
            // set the aggregate reads rather than on the answer.
            let arguments = embed_arguments(field);
            let (child_distinct, child_where, child_order, child_limit, child_offset) =
                embed_narrowing(
                    &arguments,
                    &plan,
                    schema_cache,
                    relationships,
                    &rel.target_type,
                    &child_alias,
                    max_rows,
                    param_idx,
                    values,
                    names,
                    caller,
                )?;

            let child_table =
                schema_cache.get_table(&postrust_core::api_request::QualifiedIdentifier::new(
                    &plan.foreign_schema,
                    &plan.foreign_table,
                ));
            let select = nested_aggregate_select(
                caller,
                &same,
                &child_alias,
                schema_cache,
                relationships,
                &rel.target_type,
                child_table,
                max_rows,
                alias_counter,
                param_idx,
                values,
                names,
            )?;

            let call = computed_arguments(
                rel,
                &plan,
                &postrust_sql::escape_ident(parent_alias),
                arguments.get("args"),
                param_idx,
                values,
                schema_cache,
            )?;
            let listed = plan.function.is_none()
                && names
                    .listed_columns(&plan.foreign_schema, &plan.foreign_table)
                    .is_some();
            let expression = match listed {
                false => plan.aggregate_expression(
                    parent_alias,
                    &postrust_sql::escape_ident(parent_alias),
                    &child_alias,
                    &select,
                    child_limit,
                    child_offset,
                    child_where.as_deref(),
                    child_order.as_deref(),
                    call.as_deref(),
                    &child_distinct,
                    // A GraphQL body is JSON throughout -- nothing here
                    // renders a row as text -- and Hasura keeps the order the
                    // fields were selected in.
                    postrust_core::EmbedRendering::Verbatim,
                ),
                // The same, over the columns this role has rather than over
                // the row it does not.
                true => plan
                    .correlated_rows(
                        parent_alias,
                        &postrust_sql::escape_ident(parent_alias),
                        &child_alias,
                        &format!(
                            "{}{}",
                            child_distinct,
                            names.row_columns(
                                &plan.foreign_schema,
                                &plan.foreign_table,
                                Some(&child_alias),
                            )
                        ),
                        child_limit,
                        child_offset,
                        child_where.as_deref(),
                        child_order.as_deref(),
                        call.as_deref(),
                    )
                    .map(|rows| {
                        format!(
                            "(SELECT row_to_json({alias}) FROM \
                             (SELECT {select} FROM ({rows}) AS {child}) {alias})",
                            alias = postrust_sql::escape_ident(&format!("{child_alias}_a")),
                            child = postrust_sql::escape_ident(&child_alias),
                        )
                    }),
            }
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            expressions.push((key, expression));
            continue;
        }

        let Some(rel) = available.iter().find(|r| r.name == field.name()) else {
            continue;
        };

        let plan = postrust_core::embed::EmbedPlan::resolve(&rel.relationship, schema_cache)
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;

        *alias_counter += 1;
        let child_alias = format!("e{}", alias_counter);

        let nested = build_embed_expressions(
            caller,
            schema_cache,
            relationships,
            &rel.target_type,
            &child_alias,
            // Collected, so that the recursion is over one type of iterator
            // however deep it goes.
            selected().collect::<Vec<_>>(),
            max_rows,
            alias_counter,
            param_idx,
            values,
            names,
        )?;

        // The arguments written on the embed itself.
        let arguments = embed_arguments(field);
        let (child_distinct, child_where, child_order, child_limit, child_offset) =
            embed_narrowing(
                &arguments,
                &plan,
                schema_cache,
                relationships,
                &rel.target_type,
                &child_alias,
                max_rows,
                param_idx,
                values,
                names,
                caller,
            )?;

        // Leaf fields are columns; anything that resolved to a relationship is
        // an expression instead.
        let child_relationships = relationships.get(&rel.target_type);
        let child_qi = postrust_core::api_request::QualifiedIdentifier::new(
            &plan.foreign_schema,
            &plan.foreign_table,
        );
        let child_table = schema_cache.get_table(&child_qi);
        let mut parts: Vec<String> = Vec::new();
        // The fields named so far, and whether one of them is neither a
        // column nor computed from the row: a field an extension added, which
        // is answered from columns of the row that it does not name here.
        let mut named: HashSet<&str> = HashSet::new();
        let mut whole_row = false;
        for sub in selected() {
            let name = sub.name();
            let is_relationship = child_relationships
                .map(|rels| {
                    rels.iter().any(|r| {
                        r.name == name || (r.is_list && format!("{}_aggregate", r.name) == name)
                    })
                })
                .unwrap_or(false);
            // `__typename` is answered by the schema, not the row -- and it is
            // asked for here constantly: Apollo Client adds it to every
            // selection, and a Federation router to every entity reference.
            if is_relationship || name == "__typename" {
                continue;
            }
            // A computed column inside an embed is the same call, against the
            // child's alias rather than the table.
            let column = child_table
                .map(|t| table_column_for(names, t, name))
                .unwrap_or(name);
            let computed = child_table
                .filter(|t| t.get_column(column).is_none())
                .and_then(|t| {
                    let function = names
                        .computed_source(&t.schema, &t.name, name)
                        .unwrap_or(name);
                    t.get_computed_column(function)
                });
            if computed.is_none() && child_table.is_some_and(|t| t.get_column(column).is_none()) {
                whole_row = true;
                continue;
            }
            if !named.insert(name) {
                continue;
            }
            match computed {
                Some(definition) => parts.push(format!(
                    "{} AS {}",
                    computed_call(
                        definition,
                        &format!("{}.*", postrust_sql::escape_ident(&child_alias)),
                        &postrust_sql::escape_ident(&child_alias),
                    ),
                    postrust_sql::escape_ident(name)
                )),
                // A column the child exposes under another name is selected as
                // that name, since the row it lands in is the client's.
                None if column != name => parts.push(format!(
                    "{} AS {}",
                    postrust_sql::escape_ident(column),
                    postrust_sql::escape_ident(name)
                )),
                None => parts.push(postrust_sql::escape_ident(name)),
            }
        }
        if let (true, Some(table)) = (whole_row, child_table) {
            for column in readable_columns(table, names) {
                let exposed = names
                    .column(&table.schema, &table.name, &column.name)
                    .unwrap_or(&column.name);
                if named.insert(exposed) {
                    parts.push(format!(
                        "{} AS {}",
                        postrust_sql::escape_ident(&column.name),
                        postrust_sql::escape_ident(exposed)
                    ));
                }
            }
        }
        if parts.is_empty() && nested.is_empty() {
            parts.push(
                child_table
                    .and_then(|table| rename_projection(table, &child_alias, names))
                    .unwrap_or_else(|| {
                        names.row_columns(
                            &plan.foreign_schema,
                            &plan.foreign_table,
                            Some(&child_alias),
                        )
                    }),
            );
        }
        for (field_name, expression) in nested {
            parts.push(format!(
                "{} AS {}",
                expression,
                postrust_sql::escape_ident(&field_name)
            ));
        }

        let computed_call_arguments = computed_arguments(
            rel,
            &plan,
            &postrust_sql::escape_ident(parent_alias),
            arguments.get("args"),
            param_idx,
            values,
            schema_cache,
        )?;
        let expression = plan
            .embed_expression(
                parent_alias,
                // A computed relationship is correlated by argument rather
                // than by a key: the function takes the parent row, and an
                // alias names that row.
                &postrust_sql::escape_ident(parent_alias),
                &child_alias,
                &format!("{}{}", child_distinct, parts.join(", ")),
                child_limit,
                child_offset,
                child_where.as_deref(),
                child_order.as_deref(),
                computed_call_arguments.as_deref(),
                postrust_core::EmbedRendering::Verbatim,
            )
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;

        expressions.push((key, expression));
    }

    Ok(expressions)
}

/// What embedding a relationship needs, independent of the rows involved.
///
/// The connection is passed alongside rather than held here: embedding runs on
/// the request's transaction, and a shared reference to this struct could not
/// hand out the mutable borrow the queries need.
struct EmbedContext<'c> {
    schema_cache: &'c SchemaCache,
    relationships: &'c HashMap<String, Vec<RelationshipField>>,
    max_rows: Option<i64>,
    names: &'c crate::names::NameOverrides,
}

/// Embed the relationship fields requested on `rows`.
///
/// One query per relationship per level, not one per row: the parents' join
/// keys are collected and passed as a single array. Recurses so a nested
/// selection costs one further query per relationship at each depth.
fn embed_relationships<'f>(
    conn: &'f mut sqlx::PgConnection,
    ctx: &'f EmbedContext<'f>,
    type_name: &'f str,
    selection: async_graphql::SelectionField<'f>,
    rows: &'f mut [serde_json::Value],
) -> futures::future::BoxFuture<'f, Result<(), async_graphql::Error>> {
    Box::pin(async move {
        if rows.is_empty() {
            return Ok(());
        }

        let Some(available) = ctx.relationships.get(type_name) else {
            return Ok(());
        };

        for requested in selection.selection_set() {
            let Some(rel) = available.iter().find(|r| r.name == requested.name()) else {
                continue;
            };

            let plan =
                postrust_core::embed::EmbedPlan::resolve(&rel.relationship, ctx.schema_cache)
                    .map_err(|e| async_graphql::Error::new(e.to_string()))?;

            let keys = postrust_core::embed::parent_keys(rows, &plan.local_column);

            // Project only what the selection asked for. A GraphQL selection
            // names its leaf fields, so the columns are known before the query
            // and an unrequested column need not be read, serialised, sent and
            // parsed just to be dropped.
            //
            // A nested relationship joins on a column of the child row, so that
            // column is added even when it was not selected; it is removed again
            // when the response is shaped. A selection whose sub-fields cannot
            // all be resolved to columns falls back to every column.
            let mut child_columns: Vec<String> = Vec::new();
            let mut project_everything = false;
            let child_relationships = ctx.relationships.get(&rel.target_type);
            for field in requested.selection_set() {
                let name = field.name();
                match child_relationships.and_then(|rels| rels.iter().find(|r| r.name == name)) {
                    Some(nested_rel) => {
                        match postrust_core::embed::EmbedPlan::resolve(
                            &nested_rel.relationship,
                            ctx.schema_cache,
                        ) {
                            Ok(nested_plan) => child_columns.push(nested_plan.local_column),
                            Err(_) => project_everything = true,
                        }
                    }
                    // Answered by the schema, not a column.
                    None if name == "__typename" => {}
                    // Not a column of the child: a field an extension added,
                    // answered from columns it does not name here.
                    None if ctx
                        .schema_cache
                        .get_table(&postrust_core::api_request::QualifiedIdentifier::new(
                            &plan.foreign_schema,
                            &plan.foreign_table,
                        ))
                        .is_some_and(|table| {
                            table.get_column(name).is_none()
                                && table.get_computed_column(name).is_none()
                        }) =>
                    {
                        project_everything = true
                    }
                    None => child_columns.push(name.to_string()),
                }
            }
            if project_everything || child_columns.is_empty() {
                // No columns at all is every column; for a role that may not
                // read the row whole, that is the ones it has.
                child_columns = ctx
                    .names
                    .listed_columns(&plan.foreign_schema, &plan.foreign_table)
                    .map(|listed| listed.iter().cloned().collect())
                    .unwrap_or_default();
            }

            let mut grouped = if keys.is_empty() {
                std::collections::HashMap::new()
            } else {
                let sql = plan
                    .children_grouped_sql(ctx.max_rows, &child_columns)
                    .map_err(|e| async_graphql::Error::new(e.to_string()))?;

                let fetched = sqlx::query(AssertSqlSafe(sql))
                    .bind(&keys)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(database_error)?;

                // The query returns the join key and a JSON array of that key's
                // children, grouped by PostgreSQL rather than row by row here.
                use sqlx::Row;
                let pairs: Vec<(serde_json::Value, serde_json::Value)> = fetched
                    .into_iter()
                    .filter_map(|row| {
                        Some((
                            row.try_get::<serde_json::Value, _>(0).ok()?,
                            row.try_get::<serde_json::Value, _>(1).ok()?,
                        ))
                    })
                    .collect();

                postrust_core::embed::group_from_aggregated(pairs)
            };

            // Recurse before attaching, so nested embeds land in the values
            // copied onto the parents. One query serves every child row at this
            // level, so the rows are flattened for the call and put back
            // afterwards; skipped when the selection asks for nothing deeper.
            let has_deeper_embed = ctx
                .relationships
                .get(&rel.target_type)
                .map(|rels| {
                    requested
                        .selection_set()
                        .any(|field| rels.iter().any(|r| r.name == field.name()))
                })
                .unwrap_or(false);

            if has_deeper_embed {
                let mut order: Vec<(String, usize)> = Vec::with_capacity(grouped.len());
                let mut flat: Vec<serde_json::Value> = Vec::new();
                for (key, children) in grouped.drain() {
                    order.push((key, children.len()));
                    flat.extend(children);
                }

                embed_relationships(&mut *conn, ctx, &rel.target_type, requested, &mut flat)
                    .await?;

                let mut rest = flat.into_iter();
                for (key, count) in order {
                    grouped.insert(key, rest.by_ref().take(count).collect());
                }
            }

            for row in rows.iter_mut() {
                postrust_core::embed::attach_to_parent(row, &rel.name, &plan, &grouped);
            }
        }

        Ok(())
    })
}

/// Build a `where` document that addresses exactly one row by primary key.
///
/// Used by the by-PK mutations, which take the key columns as arguments instead
/// of a free-form `where`.
fn pk_where_from_args(
    ctx: &ResolverContext<'_>,
    schema_name: &str,
    table_name: &str,
    pk_columns: &[(String, String)],
    names: &crate::names::NameOverrides,
) -> Result<serde_json::Value, async_graphql::Error> {
    if pk_columns.is_empty() {
        return Err(async_graphql::Error::new(format!(
            "\"{}\" has no primary key, so it cannot be mutated by key",
            table_name
        )));
    }

    // `update_x_by_pk` takes its key as one `pk_columns` object; the others
    // take the key columns as arguments of their own. Both spellings are what
    // a client was generated against, so both are read here.
    let from_object = ctx
        .args
        .try_get("pk_columns")
        .ok()
        .map(|v| accessor_to_json(&v));

    let mut conditions = serde_json::Map::new();
    for (col_name, _) in pk_columns {
        // Under the name the key column is exposed as, on both sides: the
        // argument the client wrote, and the predicate handed on to the same
        // builder every other `where` goes through.
        let field = names
            .column(schema_name, table_name, col_name)
            .unwrap_or(col_name);
        let value = match &from_object {
            Some(serde_json::Value::Object(map)) => map.get(field).cloned().ok_or_else(|| {
                async_graphql::Error::new(format!(
                    "pk_columns is missing the key column \"{}\"",
                    field
                ))
            })?,
            _ => {
                let arg = ctx.args.try_get(field).map_err(|_| {
                    async_graphql::Error::new(format!(
                        "missing required primary key argument \"{}\"",
                        field
                    ))
                })?;
                accessor_to_json(&arg)
            }
        };
        conditions.insert(field.to_string(), serde_json::json!({ "_eq": value }));
    }

    Ok(serde_json::Value::Object(conditions))
}

/// GraphQL scalar name to use for a primary key argument of the given
/// PostgreSQL type.
///
/// Falls back to `String` for anything that does not map to a plain scalar --
/// a composite or array key cannot be expressed as a single named argument, and
/// the value is cast to the column's type in SQL anyway.
fn pk_argument_type(pg_type: &str) -> String {
    let rendered = crate::types::pg_type_to_graphql(pg_type).to_string();
    if rendered.starts_with('[') {
        "String".to_string()
    } else {
        rendered
    }
}

/// The public GraphQL type of a primary-key argument.
///
/// SQL execution still carries the PostgreSQL type beside the key and uses it
/// for casts and binding. This is only the schema-facing type.
fn exposed_pk_argument_type(
    names: &crate::names::NameOverrides,
    schema: &str,
    table: &str,
    column: &str,
    pg_type: &str,
) -> String {
    names
        .column_type(schema, table, column)
        .map(|given| given.to_string())
        .unwrap_or_else(|| pk_argument_type(pg_type))
}

/// Convert a GraphQL type string to a TypeRef.
fn graphql_type_ref(type_str: &str) -> TypeRef {
    // Parse type string like "[Users!]!" or "String" or "Int!"
    let is_list = type_str.starts_with('[');
    let is_nn = type_str.ends_with('!');

    // Strip outer modifiers: first the trailing !, then the brackets
    let inner = if is_list {
        let stripped = type_str
            .trim_end_matches('!') // Remove outer !
            .trim_start_matches('[') // Remove [
            .trim_end_matches(']'); // Remove ]
        stripped
    } else {
        type_str.trim_end_matches('!')
    };

    let inner_nn = inner.ends_with('!');
    let base_type = inner.trim_end_matches('!');

    if is_list {
        if is_nn {
            if inner_nn {
                TypeRef::named_nn_list_nn(base_type)
            } else {
                TypeRef::named_list_nn(base_type)
            }
        } else if inner_nn {
            TypeRef::named_nn_list(base_type)
        } else {
            TypeRef::named_list(base_type)
        }
    } else if is_nn {
        TypeRef::named_nn(base_type)
    } else {
        TypeRef::named(base_type)
    }
}

/// The key serde_json wraps a number in when it is keeping its digits.
///
/// This crate reads `serde_json` with `arbitrary_precision`, so a PostgreSQL
/// `numeric` survives a round trip through JSON with every digit it had. The
/// cost is on the way in: a fractional number in a *variable* is deserialized
/// into async-graphql's own value type as a one-key object holding the text,
/// because the generic path cannot know it is looking at a number. Integers
/// are unaffected, which is why this went unnoticed until a shape arrived by
/// variable and every coordinate in it read as zero.
const NUMBER_AS_TEXT: &str = "$serde_json::private::Number";

/// The number an arbitrary-precision wrapper is holding, if that is what this
/// object is.
fn number_kept_as_text(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    if map.len() != 1 {
        return None;
    }
    let text = map.get(NUMBER_AS_TEXT)?.as_str()?;
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .filter(|value| value.is_number())
}

/// The same, applied to a whole document that came in as one.
fn plain_numbers(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => match number_kept_as_text(&map) {
            Some(number) => number,
            None => serde_json::Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, plain_numbers(v)))
                    .collect(),
            ),
        },
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(plain_numbers).collect())
        }
        other => other,
    }
}

/// Convert ValueAccessor to JSON.
fn accessor_to_json(accessor: &ValueAccessor<'_>) -> serde_json::Value {
    // Use the deserialize method if available, or convert manually
    if accessor.is_null() {
        serde_json::Value::Null
    } else if let Ok(b) = accessor.boolean() {
        serde_json::Value::Bool(b)
    } else if let Value::Number(number) = accessor.as_value() {
        // As written: a `numeric` has more digits than a double holds.
        serde_json::Value::Number(number.clone())
    } else if let Ok(s) = accessor.string() {
        serde_json::Value::String(s.to_string())
    } else if let Ok(name) = accessor.enum_name() {
        // An enum value is not a string to `string()`, and falling through to
        // null made every `order_by: {name: asc}` read as an empty direction.
        serde_json::Value::String(name.to_string())
    } else if let Ok(list) = accessor.list() {
        serde_json::Value::Array(list.iter().map(|v| accessor_to_json(&v)).collect())
    } else if let Ok(obj) = accessor.object() {
        let map: serde_json::Map<String, serde_json::Value> = obj
            .iter()
            .map(|(k, v)| (k.to_string(), accessor_to_json(&v)))
            .collect();
        match number_kept_as_text(&map) {
            Some(number) => number,
            None => serde_json::Value::Object(map),
        }
    } else {
        serde_json::Value::Null
    }
}

/// Convert async-graphql Value to JSON.
fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        // One type on both sides, and it keeps the digits it was given.
        Value::Number(n) => serde_json::Value::Number(n.clone()),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::List(arr) => serde_json::Value::Array(arr.iter().map(value_to_json).collect()),
        Value::Object(obj) => {
            let map: serde_json::Map<String, serde_json::Value> = obj
                .iter()
                .map(|(k, v)| (k.to_string(), value_to_json(v)))
                .collect();
            serde_json::Value::Object(map)
        }
        Value::Binary(b) => serde_json::Value::String(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b,
        )),
        Value::Enum(e) => serde_json::Value::String(e.to_string()),
    }
}

/// Convert JSON to async-graphql Value.
fn json_to_value(json: serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Boolean(b),
        serde_json::Value::Number(n) => Value::Number(n),
        serde_json::Value::String(s) => Value::String(s),
        serde_json::Value::Array(arr) => Value::List(arr.into_iter().map(json_to_value).collect()),
        serde_json::Value::Object(obj) => {
            let map: indexmap::IndexMap<async_graphql::Name, Value> = obj
                .into_iter()
                .map(|(k, v)| (async_graphql::Name::new(k), json_to_value(v)))
                .collect();
            Value::Object(map)
        }
    }
}

/// Register filter input types.
///
/// These are currently unreachable: the `filter` and `where` arguments are
/// declared as the `JSON` scalar, so no field references these input objects
/// and async-graphql prunes them from the published schema (introspecting
/// `IntFilterInput` returns null). They are kept as the shape to move to if
/// filters become typed per column; until then the operators a filter actually
/// supports are the ones `build_where_clause` implements, and it rejects
/// anything else rather than ignoring it.
#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use postrust_core::schema_cache::{
        Cardinality, Column, ComputedColumn, FuncVolatility, Relationship, RetType, Routine,
        RoutineParam, Table,
    };
    use postrust_core::QualifiedIdentifier;
    use std::collections::{HashMap, HashSet};

    fn entity_key_column(pg_type: &str, explicit_id: bool) -> EntityKeyColumn {
        EntityKeyColumn {
            field_name: "id".to_string(),
            column_name: "id".to_string(),
            pg_type: pg_type.to_string(),
            explicit_id,
        }
    }

    /// A double is what no number but a zero is bound as, and the text a
    /// statement is kept under says which it was.
    #[test]
    fn a_number_is_bound_with_every_digit() {
        let bound = |text: &str| {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            let serde_json::Value::Number(number) = &value else {
                panic!("{text}");
            };
            let exact = exact_number(number).map(|exact| exact.to_plain_string());
            (bound_as(&value), exact, sent_as_text(&value))
        };
        for (text, exact) in [
            ("20000000000000000001", "20000000000000000001"),
            ("1.00000000000000000002", "1.00000000000000000002"),
            ("-0.1", "-0.1"),
            ("2.5e3", "2500"),
            ("1e-3", "0.001"),
        ] {
            assert_eq!(bound(text), ('n', Some(exact.into()), false), "{text}");
        }
        assert_eq!(bound("7").0, 'i');
        for zero in ["0.0", "-0.0", "0e9"] {
            assert_eq!(bound(zero).0, 'f', "{zero}");
        }
        // Not expanded, and not rounded either.
        for far in ["1e999999999", "1e-999999999", "1e99999999999999999999"] {
            assert_eq!(bound(far), ('t', None, true), "{far}");
        }
        assert_eq!(bound(&"7".repeat(1001)), ('t', None, true));
    }

    #[test]
    fn federation_integer_keys_reject_strings() {
        let column = entity_key_column("int4", false);

        assert_eq!(
            normalize_entity_key_value("users", &column, &serde_json::json!(2)).unwrap(),
            serde_json::json!(2)
        );
        let error = normalize_entity_key_value("users", &column, &serde_json::json!("2"))
            .expect_err("a GraphQL Int cannot be a string");
        assert_eq!(
            error.message,
            "entity representation for \"users\" has invalid key field \"id\": expected a value compatible with PostgreSQL type \"int4\", found a string"
        );
    }

    #[test]
    fn federation_bigint_keys_accept_exact_decimal_strings() {
        let column = entity_key_column("int8", false);

        assert_eq!(
            normalize_entity_key_value("users", &column, &serde_json::json!(7)).unwrap(),
            serde_json::json!(7)
        );
        assert_eq!(
            normalize_entity_key_value("users", &column, &serde_json::json!("9007199254740993"))
                .unwrap(),
            serde_json::json!(9_007_199_254_740_993_i64)
        );
        assert!(normalize_entity_key_value(
            "users",
            &column,
            &serde_json::json!("9223372036854775808")
        )
        .is_err());
        assert!(normalize_entity_key_value("users", &column, &serde_json::json!("7.5")).is_err());
    }

    #[test]
    fn federation_numeric_keys_accept_exact_decimal_strings() {
        let column = entity_key_column("numeric", false);

        assert_eq!(
            normalize_entity_key_value("users", &column, &serde_json::json!(7.5)).unwrap(),
            serde_json::json!("7.5")
        );
        assert_eq!(
            normalize_entity_key_value(
                "users",
                &column,
                &serde_json::json!("9007199254740993.123456789")
            )
            .unwrap(),
            serde_json::json!("9007199254740993.123456789")
        );
        assert!(
            normalize_entity_key_value("users", &column, &serde_json::json!("not-a-number"))
                .is_err()
        );
    }

    #[test]
    fn federation_integer_backed_ids_have_one_normal_form() {
        let column = entity_key_column("int4", true);

        let number = normalize_entity_key_value("users", &column, &serde_json::json!(2)).unwrap();
        let string = normalize_entity_key_value("users", &column, &serde_json::json!("2")).unwrap();
        assert_eq!(number, serde_json::json!(2));
        assert_eq!(string, number);
        assert!(normalize_entity_key_value("users", &column, &serde_json::json!("two")).is_err());
    }

    #[test]
    fn federation_text_backed_ids_normalize_integer_input_to_text() {
        let column = entity_key_column("text", true);

        let number = normalize_entity_key_value("users", &column, &serde_json::json!(2)).unwrap();
        let string = normalize_entity_key_value("users", &column, &serde_json::json!("2")).unwrap();
        assert_eq!(number, serde_json::json!("2"));
        assert_eq!(string, number);
    }

    #[test]
    fn federation_uuid_backed_ids_are_validated_and_canonicalized() {
        let column = entity_key_column("uuid", true);

        assert_eq!(
            normalize_entity_key_value(
                "users",
                &column,
                &serde_json::json!("550E8400-E29B-41D4-A716-446655440000")
            )
            .unwrap(),
            serde_json::json!("550e8400-e29b-41d4-a716-446655440000")
        );
        assert!(
            normalize_entity_key_value("users", &column, &serde_json::json!("not-a-uuid")).is_err()
        );
    }

    fn create_test_table(name: &str) -> Table {
        let mut columns = IndexMap::new();
        columns.insert(
            "id".into(),
            Column {
                name: "id".into(),
                description: None,
                nullable: false,
                data_type: "integer".into(),
                nominal_type: "int4".into(),
                qualified_type: String::new(),
                foreign_type: false,
                max_len: None,
                default: Some("nextval('id_seq')".into()),
                enum_values: vec![],
                is_pk: true,
                position: 1,
                always_generated: false,
                domain_type: None,
            },
        );
        columns.insert(
            "name".into(),
            Column {
                name: "name".into(),
                description: None,
                nullable: false,
                data_type: "text".into(),
                nominal_type: "text".into(),
                qualified_type: String::new(),
                foreign_type: false,
                max_len: None,
                default: None,
                enum_values: vec![],
                is_pk: false,
                position: 2,
                always_generated: false,
                domain_type: None,
            },
        );

        Table {
            schema: "public".into(),
            name: name.into(),
            description: None,
            is_view: false,
            insertable: true,
            updatable: true,
            deletable: true,
            pk_cols: vec!["id".into()],
            unique_constraints: Vec::new(),
            columns,
            computed_columns: Default::default(),
            is_partitioned: false,
        }
    }

    fn create_test_schema_cache() -> SchemaCache {
        let mut tables = HashMap::new();
        let users = create_test_table("users");
        tables.insert(users.qualified_identifier(), users);

        SchemaCache {
            tables,
            relationships: HashMap::new(),
            routines: HashMap::new(),
            timezones: HashSet::new(),
            media_handlers: HashMap::new(),
            pg_version: 150000,
            representations: Default::default(),
            privileges: Default::default(),
        }
    }

    fn add_test_table(cache: &mut SchemaCache, name: &str) {
        let table = create_test_table(name);
        cache.tables.insert(table.qualified_identifier(), table);
    }

    fn add_test_posts_relationship(cache: &mut SchemaCache) {
        let users = QualifiedIdentifier::new("public", "users");
        cache.relationships.insert(
            (users.clone(), "public".into()),
            vec![Relationship::ForeignKey {
                table: users,
                foreign_table: QualifiedIdentifier::new("public", "posts"),
                is_self: false,
                cardinality: Cardinality::O2M {
                    constraint: "posts_user_id_fkey".into(),
                    columns: vec![("id".into(), "user_id".into())],
                },
                table_is_view: false,
                foreign_table_is_view: false,
                constraint_name: "posts_user_id_fkey".into(),
            }],
        );
    }

    // ============================================================================
    // Type Reference Tests
    // ============================================================================

    #[test]
    fn test_graphql_type_ref_simple() {
        let _type_ref = graphql_type_ref("String");
        // TypeRef doesn't implement PartialEq, so we just test it doesn't panic
    }

    #[test]
    fn test_graphql_type_ref_non_null() {
        let _type_ref = graphql_type_ref("String!");
    }

    #[test]
    fn test_graphql_type_ref_list() {
        let _type_ref = graphql_type_ref("[String]");
    }

    #[test]
    fn test_graphql_type_ref_list_non_null() {
        let _type_ref = graphql_type_ref("[String!]!");
    }

    // ============================================================================
    // Value Conversion Tests
    // ============================================================================

    #[test]
    fn test_value_to_json_null() {
        let value = Value::Null;
        let json = value_to_json(&value);
        assert_eq!(json, serde_json::Value::Null);
    }

    #[test]
    fn test_value_to_json_boolean() {
        let value = Value::Boolean(true);
        let json = value_to_json(&value);
        assert_eq!(json, serde_json::Value::Bool(true));
    }

    #[test]
    fn test_value_to_json_number() {
        let value = Value::Number(42.into());
        let json = value_to_json(&value);
        assert_eq!(json, serde_json::json!(42));
    }

    #[test]
    fn test_value_to_json_string() {
        let value = Value::String("hello".to_string());
        let json = value_to_json(&value);
        assert_eq!(json, serde_json::Value::String("hello".to_string()));
    }

    #[test]
    fn test_value_to_json_list() {
        let value = Value::List(vec![Value::Number(1.into()), Value::Number(2.into())]);
        let json = value_to_json(&value);
        assert_eq!(json, serde_json::json!([1, 2]));
    }

    #[test]
    fn test_json_to_value_null() {
        let json = serde_json::Value::Null;
        let value = json_to_value(json);
        assert!(matches!(value, Value::Null));
    }

    #[test]
    fn test_json_to_value_boolean() {
        let json = serde_json::Value::Bool(false);
        let value = json_to_value(json);
        assert!(matches!(value, Value::Boolean(false)));
    }

    #[test]
    fn test_json_to_value_number() {
        let json = serde_json::json!(123);
        let value = json_to_value(json);
        assert!(matches!(value, Value::Number(_)));
    }

    #[test]
    fn test_json_to_value_string() {
        let json = serde_json::Value::String("test".to_string());
        let value = json_to_value(json);
        assert!(matches!(value, Value::String(_)));
    }

    #[test]
    fn test_json_to_value_array() {
        let json = serde_json::json!([1, 2, 3]);
        let value = json_to_value(json);
        assert!(matches!(value, Value::List(_)));
    }

    #[test]
    fn test_json_to_value_object() {
        let json = serde_json::json!({"key": "value"});
        let value = json_to_value(json);
        assert!(matches!(value, Value::Object(_)));
    }

    // ============================================================================
    // Schema Building Tests
    // ============================================================================

    #[test]
    fn test_build_dynamic_schema() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let result = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        );
        if let Err(ref e) = result {
            eprintln!("Schema build error: {:?}", e);
        }
        assert!(result.is_ok(), "Schema build failed: {:?}", result.err());
    }

    #[test]
    fn a_sanitized_row_type_scalar_does_not_replace_its_table_object() {
        let mut cache = create_test_schema_cache();
        let mut fa_cases = create_test_table("fa_cases");
        fa_cases.schema = "app".into();
        cache
            .tables
            .insert(fa_cases.qualified_identifier(), fa_cases);
        let routine = Routine {
            schema: "app".into(),
            name: "fa_cases_identity".into(),
            description: None,
            params: vec![
                RoutineParam {
                    name: "users".into(),
                    param_type: "public.users".into(),
                    type_max_length: "public.users".into(),
                    required: true,
                    variadic: false,
                    session: false,
                },
                RoutineParam {
                    name: "other".into(),
                    param_type: "app.fa_cases".into(),
                    type_max_length: "app.fa_cases".into(),
                    required: true,
                    variadic: false,
                    session: false,
                },
            ],
            return_type: RetType::Single("boolean".into()),
            returns_composite: false,
            volatility: FuncVolatility::Immutable,
            has_variadic: false,
            isolation_level: None,
            settings: vec![],
            is_procedure: false,
            media_type: None,
            media_base_type: None,
            output_columns: vec![],
        };
        cache
            .routines
            .insert(routine.qualified_identifier(), vec![routine]);
        cache
            .tables
            .get_mut(&QualifiedIdentifier::new("public", "users"))
            .unwrap()
            .computed_columns
            .insert(
                "fa_case".into(),
                ComputedColumn {
                    function: QualifiedIdentifier::new("app", "fa_cases_identity"),
                    data_type: "boolean".into(),
                    description: None,
                    row_argument: Some("users".into()),
                    session_argument: None,
                    takes_arguments: true,
                },
            );

        let config = SchemaConfig::default().with_schemas(vec!["public".into(), "app".into()]);
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("a schema with a row-typed function argument should build");
        let sdl = schema.sdl();

        assert!(sdl.contains("type app_fa_cases "), "table object:\n{sdl}");
        assert!(
            sdl.contains("scalar pg_type__app_fa_cases"),
            "row-type scalar:\n{sdl}"
        );
        assert!(
            !sdl.contains("scalar app_fa_cases\n"),
            "the scalar did not replace the table object:\n{sdl}"
        );
        assert!(
            sdl.contains("The PostgreSQL `app.fa_cases` type."),
            "the scalar description names the real type:\n{sdl}"
        );
    }

    #[test]
    fn a_scalar_description_does_not_take_its_array_spelling() {
        let mut cache = create_test_schema_cache();
        let users = cache
            .tables
            .get_mut(&QualifiedIdentifier::new("public", "users"))
            .unwrap();
        users.columns.insert(
            "identifiers".into(),
            Column {
                name: "identifiers".into(),
                description: None,
                nullable: true,
                data_type: "ARRAY".into(),
                nominal_type: "_uuid".into(),
                qualified_type: String::new(),
                foreign_type: false,
                max_len: None,
                default: None,
                enum_values: vec![],
                is_pk: false,
                position: 3,
                always_generated: false,
                domain_type: None,
            },
        );

        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("a schema with a uuid array column should build");
        let sdl = schema.sdl();

        assert!(
            sdl.contains("The PostgreSQL `uuid` type."),
            "the scalar is described by its GraphQL name:\n{sdl}"
        );
        assert!(
            !sdl.contains("The PostgreSQL `_uuid` type."),
            "the array spelling is not the scalar's type:\n{sdl}"
        );
    }

    #[test]
    fn a_column_type_override_reaches_fields_and_key_arguments() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"column_types": {"id": "ID"}}}}"#,
        )
        .unwrap();
        let config = SchemaConfig {
            names: names.clone(),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("schema with an ID override should build");
        let sdl = schema.sdl();

        let input_body = |name: &str| {
            sdl.split_once(&format!("input {name} {{"))
                .and_then(|(_, rest)| rest.split_once('}'))
                .map(|(body, _)| body.to_string())
                .unwrap_or_else(|| panic!("missing input {name}:\n{sdl}"))
        };

        assert!(sdl.contains("id: ID!"), "object and input fields:\n{sdl}");
        assert!(
            sdl.contains("users_by_pk(id: ID!): users"),
            "query key argument:\n{sdl}"
        );
        assert!(
            sdl.contains("delete_users_by_pk(id: ID!): users"),
            "delete key argument:\n{sdl}"
        );
        assert!(
            input_body("users_pk_columns_input").contains("id: ID!"),
            "update key input:\n{sdl}"
        );
        assert!(
            input_body("users_bool_exp").contains("id: ID_comparison_exp"),
            "comparison input:\n{sdl}"
        );
        assert!(
            input_body("users_insert_input").contains("id: ID"),
            "write input:\n{sdl}"
        );
    }

    #[test]
    fn a_type_prefix_names_the_complete_dynamic_schema() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig {
            type_prefix: Some("test".into()),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("a prefixed schema should build");
        let sdl = schema.sdl();

        assert!(sdl.contains("type test_users "), "object type:\n{sdl}");
        assert!(sdl.contains("test_users("), "query root:\n{sdl}");
        assert!(sdl.contains("test_users_by_pk("), "by-PK root:\n{sdl}");
        assert!(sdl.contains("test_users_bool_exp"), "derived input:\n{sdl}");
        assert!(
            sdl.contains("test_users_aggregate"),
            "aggregate type:\n{sdl}"
        );
        assert!(sdl.contains("test_insert_users("), "mutation root:\n{sdl}");
    }

    #[test]
    fn federation_is_absent_by_default() {
        let cache = create_test_schema_cache();
        let generated = build_schema(&cache, &SchemaConfig::default());
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("a non-federated schema should build");
        let sdl = schema.sdl();

        assert!(!sdl.contains("_Service"), "service type:\n{sdl}");
        assert!(!sdl.contains("_service"), "service field:\n{sdl}");
        assert!(!sdl.contains("@key"), "federation key:\n{sdl}");
    }

    #[test]
    fn federation_entity_selections_respect_fragment_type_conditions() {
        let document = async_graphql::parser::parse_query(
            r#"
            query {
              _entities(representations: []) {
                __typename
                ... on authors { id items { title } }
                ...ShopFields
                ... { common }
                ...EntityName
              }
            }
            fragment ShopFields on shops { id items { sku } }
            fragment EntityName on _Entity { __typename }
            "#,
        )
        .expect("query parses");
        let (_, operation) = document.operations.iter().next().expect("one operation");
        let entity = operation
            .node
            .selection_set
            .node
            .items
            .iter()
            .find_map(|selection| match &selection.node {
                Selection::Field(field) if field.node.name.node == "_entities" => Some(&field.node),
                _ => None,
            })
            .expect("_entities field");

        assert_eq!(
            entity_field_applicability(&entity.selection_set.node, &document.fragments, "authors"),
            vec![true, true, true, false, false, true, true]
        );
        assert_eq!(
            entity_field_applicability(&entity.selection_set.node, &document.fragments, "shops"),
            vec![true, false, false, true, true, true, true]
        );
    }

    #[tokio::test]
    async fn federation_entity_lists_allow_null_members() {
        let entity =
            Object::new("widgets").field(Field::new("id", TypeRef::named_nn(TypeRef::INT), |_| {
                FieldFuture::new(async { Ok(Some(Value::from(2))) })
            }));
        let union = Union::new("_Entity").possible_type("widgets");
        let query = Object::new("Query").field(Field::new(
            "_entities",
            TypeRef::named_list_nn("_Entity"),
            |_| {
                FieldFuture::new(async {
                    Ok(Some(FieldValue::list([
                        FieldValue::NULL,
                        FieldValue::NULL.with_type("widgets"),
                    ])))
                })
            },
        ));
        let schema = Schema::build("Query", None, None)
            .extension(NullableFederationEntity)
            .register(entity)
            .register(union)
            .register(query)
            .finish()
            .expect("schema builds");

        let response = schema
            .execute("{ _entities { ... on widgets { id } } }")
            .await;

        assert!(response.errors.is_empty(), "{:?}", response.errors);
        assert_eq!(
            response.data,
            async_graphql::value!({ "_entities": [null, { "id": 2 }] })
        );
    }

    #[test]
    fn federation_metadata_is_byte_for_byte_inert_when_disabled() {
        let cache = create_test_schema_cache();
        let sdl_for = |config: SchemaConfig| {
            let generated = build_schema(&cache, &config);
            build_dynamic_schema(
                &generated,
                &cache,
                None,
                None,
                Arc::new(config.names.clone()),
                std::time::Duration::from_secs(30),
                None,
                &[],
            )
            .expect("schema should build")
            .sdl()
        };

        let baseline = sdl_for(SchemaConfig {
            type_prefix: Some("test".into()),
            ..SchemaConfig::default()
        });
        let with_disabled_federation_metadata = sdl_for(SchemaConfig {
            enable_federation: false,
            type_prefix: Some("test".into()),
            names: crate::names::NameOverrides::parse(
                r#"{"tables": {"public.users": {"federation": {"shared": true}}}}"#,
            )
            .expect("metadata"),
            ..SchemaConfig::default()
        });

        assert_eq!(with_disabled_federation_metadata, baseline);
        assert!(
            with_disabled_federation_metadata.contains("type test_users "),
            "prefixed object type remains when federation is disabled:\n{with_disabled_federation_metadata}"
        );
        assert!(
            !with_disabled_federation_metadata.contains("_Service"),
            "service type:\n{with_disabled_federation_metadata}"
        );
        assert!(
            !with_disabled_federation_metadata.contains("@key"),
            "federation key:\n{with_disabled_federation_metadata}"
        );
    }

    #[test]
    fn shared_entities_are_shareable_at_the_type_level() {
        let federation_sdl = |shared: bool| {
            let mut cache = create_test_schema_cache();
            add_test_table(&mut cache, "posts");
            add_test_posts_relationship(&mut cache);
            let names = match shared {
                true => crate::names::NameOverrides::parse(
                    r#"{"tables": {"public.users": {"federation": {"shared": true}}}}"#,
                )
                .expect("metadata"),
                false => crate::names::NameOverrides::default(),
            };
            let config = SchemaConfig {
                enable_federation: true,
                type_prefix: Some("test".into()),
                names: names.clone(),
                ..SchemaConfig::default()
            };
            let generated = build_schema(&cache, &config);
            build_dynamic_schema(
                &generated,
                &cache,
                None,
                None,
                Arc::new(names),
                std::time::Duration::from_secs(30),
                None,
                &[],
            )
            .expect("federated schema should build")
            .sdl_with_options(async_graphql::SDLExportOptions::new().federation())
        };

        // `@shareable` on the type covers every field on it, relationships
        // and their aggregates included, so it is not repeated per field.
        let shared = federation_sdl(true);
        assert!(
            shared.contains("type users @key(fields: \"id\") @shareable"),
            "shared entity type:\n{shared}"
        );
        assert!(
            shared.contains("): [test_posts!]!") && shared.contains("): test_posts_aggregate!"),
            "shared relationship fields:\n{shared}"
        );
        assert!(
            !shared.contains("): [test_posts!]! @shareable")
                && !shared.contains("): test_posts_aggregate! @shareable"),
            "field-level @shareable is redundant under a shareable type:\n{shared}"
        );

        let not_shared = federation_sdl(false);
        assert!(
            not_shared.contains("type test_users @key(fields: \"id\") {"),
            "non-shared entity type must not be shareable:\n{not_shared}"
        );
        assert!(
            !not_shared.contains(" @shareable"),
            "nothing in a schema without shared entities is shareable:\n{not_shared}"
        );
    }

    #[tokio::test]
    async fn federation_exposes_service_sdl_and_entity_keys() {
        let mut cache = create_test_schema_cache();
        add_test_table(&mut cache, "posts");
        let config = SchemaConfig {
            enable_federation: true,
            type_prefix: Some("test".into()),
            names: crate::names::NameOverrides::parse(
                r#"{"tables": {"public.users": {"federation": {"shared": true}}}}"#,
            )
            .expect("metadata"),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("a federated schema should build");
        let sdl = schema.sdl();
        let federation_sdl =
            schema.sdl_with_options(async_graphql::SDLExportOptions::new().federation());

        assert!(sdl.contains("_Service"), "service type:\n{sdl}");
        assert!(sdl.contains("_service"), "service field:\n{sdl}");
        assert!(
            federation_sdl.contains("type users @key(fields: \"id\") @shareable"),
            "users key and type-level @shareable:\n{federation_sdl}"
        );
        assert!(
            federation_sdl.contains("@shareable"),
            "shared field directive:\n{federation_sdl}"
        );
        assert!(sdl.contains("type users "), "shared object type:\n{sdl}");
        assert!(
            !sdl.contains("type test_users "),
            "prefixed shared object type:\n{sdl}"
        );
        assert!(sdl.contains("test_users("), "query root:\n{sdl}");
        assert!(sdl.contains("test_users_by_pk("), "by-PK root:\n{sdl}");
        assert!(sdl.contains("test_users_bool_exp"), "derived input:\n{sdl}");
        assert!(
            !sdl.contains("input users_bool_exp "),
            "unprefixed derived input:\n{sdl}"
        );
        assert!(
            sdl.contains("test_users_aggregate"),
            "aggregate type:\n{sdl}"
        );
        assert!(
            !sdl.contains("type users_aggregate "),
            "unprefixed aggregate type:\n{sdl}"
        );
        assert!(
            sdl.contains("test_users_mutation_response"),
            "mutation response type:\n{sdl}"
        );
        assert!(
            !sdl.contains("type users_mutation_response "),
            "unprefixed mutation response type:\n{sdl}"
        );
        assert!(
            sdl.contains("type test_posts {"),
            "non-shared object type remains prefixed:\n{sdl}"
        );
        assert!(
            !sdl.contains("type posts {"),
            "non-shared object type must not become unprefixed:\n{sdl}"
        );
        assert!(sdl.contains("test_posts("), "prefixed posts root:\n{sdl}");
        assert!(
            sdl.contains("test_posts_bool_exp"),
            "prefixed posts bool_exp:\n{sdl}"
        );

        let response = schema.execute("{ _service { sdl } }").await;
        assert!(
            response.errors.is_empty(),
            "service query errors: {:?}",
            response.errors
        );
        let service = response.data.into_json().expect("service response JSON");
        let service_sdl = service
            .get("_service")
            .and_then(|value| value.get("sdl"))
            .and_then(serde_json::Value::as_str)
            .expect("service SDL string");
        assert!(
            service_sdl.contains("type Query"),
            "federation root type:\n{service_sdl}"
        );
        assert!(
            service_sdl.contains("test_users("),
            "query fields are on the federation root:\n{service_sdl}"
        );
        assert!(
            service_sdl.contains("test_posts("),
            "non-shared query fields are on the federation root:\n{service_sdl}"
        );
        assert!(
            !service_sdl.contains("type query_root"),
            "Apollo composition treats query_root as an ordinary object without a schema definition:\n{service_sdl}"
        );
        assert!(
            service_sdl.contains("type users @key(fields: \"id\")"),
            "{service_sdl}"
        );
        assert!(
            service_sdl.contains("type test_posts @key(fields: \"id\")"),
            "{service_sdl}"
        );
    }

    /// `_exists` becomes a subselect over the table it names, correlated with
    /// nothing -- which is the difference between it and a relationship.
    #[test]
    fn exists_is_a_subselect_over_another_table() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::default();
        let relationships: HashMap<String, Vec<RelationshipField>> = HashMap::new();
        let scope = WhereScope::table("public", "users", "users", &names)
            .with_resolution(&cache, &relationships);

        let mut param_idx = 1usize;
        let mut values: Vec<serde_json::Value> = Vec::new();
        let mut aliases = 0usize;
        let sql = build_condition(
            &serde_json::json!({
                "_exists": {"_table": "users", "_where": {"name": {"_eq": "Ann"}}}
            }),
            &scope,
            &mut param_idx,
            &mut values,
            &mut aliases,
        )
        .expect("compiles")
        .expect("constrains something");

        assert_eq!(
            sql,
            "EXISTS (SELECT 1 FROM \"public\".\"users\" AS \"pgrst_exists_1\" \
             WHERE \"pgrst_exists_1\".\"name\" = $1::text)"
        );
        assert_eq!(values, vec![serde_json::json!("Ann")]);
    }

    /// The identities a permission's filter may lean on: nothing to OR is no
    /// row, and the negation of what constrains nothing is no row either --
    /// while the negation of no row is every row, which is how a role
    /// inheriting "every row" from one parent is written down.
    #[test]
    fn not_and_or_of_nothing() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::default();
        let relationships: HashMap<String, Vec<RelationshipField>> = HashMap::new();
        let scope = WhereScope::table("public", "users", "users", &names)
            .with_resolution(&cache, &relationships);
        let sql = |expression: serde_json::Value| {
            build_condition(&expression, &scope, &mut 1, &mut Vec::new(), &mut 0).expect("compiles")
        };
        assert_eq!(
            sql(serde_json::json!({"_or": []})).as_deref(),
            Some("false")
        );
        assert_eq!(
            sql(serde_json::json!({"_not": {}})).as_deref(),
            Some("false")
        );
        assert_eq!(
            sql(serde_json::json!({"_not": {"_and": []}})).as_deref(),
            Some("false")
        );
        assert_eq!(
            sql(serde_json::json!({"_not": {"_or": []}})).as_deref(),
            Some("NOT (false)")
        );
        assert_eq!(sql(serde_json::json!({"_and": []})), None);
    }

    /// A null where a condition belongs was no condition, and no condition
    /// is every row: `delete_project(where: {owner: null})` deleted every
    /// project the role could. Each is refused, as Hasura refuses it.
    /// A null a client compares with is refused; one it asks about, and a
    /// value that is not null, are not.
    #[test]
    fn a_null_compared_with_is_refused_in_what_a_client_wrote() {
        use serde_json::json;
        for refused in [
            json!({"id": {"_eq": null}}),
            json!({"id": {"_gt": 1, "_lt": null}}),
            json!({"title": null}),
            json!({"_not": {"id": {"_neq": null}}}),
            json!({"_or": [{"id": {"_eq": 2}}, {"id": {"_in": null}}]}),
            json!({"_and": {"id": {"_eq": null}}}),
            json!({"author": {"name": {"_eq": null}}}),
            json!({"posts_aggregate": {"count": {"predicate": {"_gt": null}}}}),
            json!({"posts_aggregate": {"count": {"predicate": {"_gt": 0},
                   "filter": {"id": {"_eq": null}}}}}),
        ] {
            assert!(no_null_compared(&refused).is_err(), "{refused}");
            assert!(
                and_predicates(Some(refused.clone()), None).is_err(),
                "{refused}"
            );
        }
        for read in [
            json!({}),
            json!({"id": {"_eq": 1}}),
            json!({"id": {"_is_null": true}}),
            json!({"id": 1}),
            json!({"_or": [{"id": {"_in": [1, 2]}}, {"author": {"name": {"_eq": "a"}}}]}),
            json!({"posts_aggregate": {"count": {"predicate": {"_gt": 0}, "distinct": true}}}),
            json!({"meta": {"_contains": {"kind": null}}}),
        ] {
            assert!(no_null_compared(&read).is_ok(), "{read}");
        }
        // A permission is read as it was: only the request's half is checked.
        let permission = json!({"deleted_at": {"_eq": null}});
        assert!(and_predicates(None, Some(permission)).is_ok());
    }

    #[test]
    fn what_is_not_an_expression_is_refused_where_one_belongs() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::default();
        let relationships: HashMap<String, Vec<RelationshipField>> = HashMap::new();
        let scope = WhereScope::table("public", "users", "users", &names)
            .with_resolution(&cache, &relationships);
        for refused in [
            serde_json::json!({"_not": null}),
            serde_json::json!({"_and": [null]}),
            serde_json::json!({"_or": [{"id": {"_eq": 1}}, null]}),
            serde_json::json!({"_not": 3}),
            serde_json::json!({"id": {"_is_null": null}}),
            serde_json::json!({"id": {"_cast": {"String": null}}}),
        ] {
            let error = build_condition(&refused, &scope, &mut 1, &mut Vec::new(), &mut 0)
                .expect_err(&refused.to_string());
            assert!(
                format!("{:?}", error.extensions).contains("validation-failed"),
                "{refused}: {error:?}"
            );
        }
    }

    /// An `_or` with a member that constrains nothing matches every row in
    /// Hasura. Here the member is left out, so fewer match -- which under a
    /// `_not` is more: `_not: {_or: [{}]}` was every row. Whichever side of
    /// a `_not` it is on, it is now read so that no more rows match than
    /// Hasura gives.
    #[test]
    fn an_or_with_an_empty_member_never_matches_more_than_it_does_in_hasura() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::default();
        let relationships: HashMap<String, Vec<RelationshipField>> = HashMap::new();
        let scope = WhereScope::table("public", "users", "users", &names)
            .with_resolution(&cache, &relationships);
        let sql = |expression: serde_json::Value| {
            build_condition(&expression, &scope, &mut 1, &mut Vec::new(), &mut 0)
                .expect("compiles")
                .expect("a condition")
        };
        assert_eq!(sql(serde_json::json!({"_or": [{}]})), "false");
        assert_eq!(
            sql(serde_json::json!({"_not": {"_or": [{}]}})),
            "NOT (true)"
        );
        assert_eq!(
            sql(serde_json::json!({"_not": {"_not": {"_or": [{}]}}})),
            "NOT (NOT (false))"
        );
        let with_one = sql(serde_json::json!({"_not": {"_or": [{}, {"id": {"_eq": 1}}]}}));
        assert_eq!(with_one, "NOT (true)");
    }

    /// A `_table` nobody has is refused rather than written into the query.
    #[test]
    fn exists_names_a_table_the_server_has() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::default();
        let relationships: HashMap<String, Vec<RelationshipField>> = HashMap::new();
        let scope = WhereScope::table("public", "users", "users", &names)
            .with_resolution(&cache, &relationships);
        let error = build_condition(
            &serde_json::json!({"_exists": {"_table": "nowhere", "_where": {}}}),
            &scope,
            &mut 1,
            &mut Vec::new(),
            &mut 0,
        )
        .expect_err("a table that is not there is an error");
        assert!(
            error.message.contains("public.nowhere"),
            "{}",
            error.message
        );
    }

    /// A role granted "how many" and not "which" gets the count and no rows.
    ///
    /// A select permission naming no columns, with `allow_aggregations`, is
    /// Hasura's way of writing that. The table has an aggregate root and no
    /// row type, so `nodes` is not there to be a list of one -- and `count`
    /// takes no `columns`, because there are none to name.
    #[test]
    fn a_table_a_role_may_count_and_not_read_has_a_count_and_no_rows() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"permissions":
                 {"counter": {"select": {"columns": [], "filter": {},
                                         "allow_aggregations": true}}}}}}"#,
        )
        .unwrap();
        let view = crate::role::cache_for_role(&cache, &names, "counter", false);
        assert!(!view.tables.is_empty(), "the table is there to be counted");

        let config = SchemaConfig {
            names: names.clone(),
            role: Some("counter".to_string()),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&view, &config);
        let schema = build_dynamic_schema(
            &generated,
            &view,
            None,
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            Some("counter"),
            &[],
        )
        .expect("a role that may only count still has a buildable schema");
        let sdl = schema.sdl();

        assert!(
            sdl.contains("users_aggregate"),
            "the count is there:\n{}",
            sdl
        );
        assert!(sdl.contains("count: Int!"), "and it is a count:\n{}", sdl);
        // No row type, so nothing that would answer with one.
        assert!(!sdl.contains("type users "), "no row type:\n{}", sdl);
        assert!(
            !sdl.contains("nodes"),
            "and no rows beside the numbers:\n{}",
            sdl
        );
        assert!(
            !sdl.contains("users_select_column"),
            "no column enum to order by or count over:\n{}",
            sdl
        );
        // The functions that read column data are absent with the columns.
        assert!(!sdl.contains("users_max_fields"), "no max:\n{}", sdl);
    }

    /// A role granted `insert` and no `select` gets the write and no type.
    ///
    /// Hasura's own corpus does this eight times over. What has to hold is
    /// that the schema still builds: `insert_users` is there, `users` is not,
    /// and the response the insert answers with has no `returning` to name a
    /// type that does not exist.
    #[test]
    fn a_table_a_role_may_only_write_gets_the_write_and_no_type() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"permissions":
                 {"writer": {"insert": {"columns": "*", "check": {}}}}}}}"#,
        )
        .unwrap();
        let view = crate::role::cache_for_role(&cache, &names, "writer", false);
        let config = SchemaConfig {
            names: names.clone(),
            role: Some("writer".to_string()),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&view, &config);

        let schema = build_dynamic_schema(
            &generated,
            &view,
            None,
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            Some("writer"),
            &[],
        )
        .expect("a role that may only write still has a buildable schema");
        let sdl = schema.sdl();

        assert!(
            sdl.contains("insert_users("),
            "the write is there:\n{}",
            sdl
        );
        assert!(
            sdl.contains("users_insert_input"),
            "and its input:\n{}",
            sdl
        );
        // No row type, and so none of the three fields that answer with one.
        assert!(!sdl.contains("type users "), "no row type:\n{}", sdl);
        assert!(!sdl.contains("insert_users_one"), "no insert_one:\n{}", sdl);
        assert!(
            !sdl.contains("returning"),
            "and nothing to return:\n{}",
            sdl
        );
        assert!(
            sdl.contains("users_mutation_response"),
            "the count is still answered:\n{}",
            sdl
        );
        assert!(
            !sdl.contains("_mutation_response_mutation_response"),
            "and no type is named twice over:\n{}",
            sdl
        );
    }

    /// `reader`'s schema where `users` has `posts`, and `posts` is granted by
    /// this select permission. `users` is granted without conditions.
    fn schema_where_posts_are(select: &str, federation: bool) -> Schema {
        let mut cache = create_test_schema_cache();
        add_test_table(&mut cache, "posts");
        add_test_posts_relationship(&mut cache);
        let names = crate::names::NameOverrides::parse(&format!(
            r#"{{"tables": {{
                 "public.users": {{"permissions": {{"reader": {{"select":
                    {{"columns": "*", "filter": {{}}}}}}}}}},
                 "public.posts": {{"permissions": {{"reader": {{"select": {select}}}}}}}}}}}"#
        ))
        .expect("the document parses");
        let view = crate::role::cache_for_role(&cache, &names, "reader", false);
        let config = SchemaConfig {
            names: names.clone(),
            role: Some("reader".to_string()),
            enable_subscriptions: true,
            enable_federation: federation,
            ..SchemaConfig::default()
        };
        let generated = build_schema(&view, &config);
        let subscriptions = generate_subscription_fields(&view, &generated);
        build_dynamic_schema(
            &generated,
            &view,
            Some(&subscriptions),
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            Some("reader"),
            &[],
        )
        .expect("the schema builds")
    }

    /// The `posts` fields a client sees on each root, by asking for them.
    async fn posts_roots(schema: &Schema) -> [Vec<String>; 2] {
        let answer = schema
            .execute(
                "{ __schema { queryType { fields { name } }
                              subscriptionType { fields { name } } } }",
            )
            .await;
        assert!(answer.errors.is_empty(), "{:?}", answer.errors);
        let answer = answer.data.into_json().expect("introspection is JSON");
        ["queryType", "subscriptionType"].map(|root| {
            answer["__schema"][root]["fields"]
                .as_array()
                .expect("the root has fields")
                .iter()
                .filter_map(|field| field["name"].as_str())
                .filter(|name| name.starts_with("posts"))
                .map(str::to_string)
                .collect()
        })
    }

    /// Absent is all of them, empty is none, and a list is what it says -- on
    /// each root by that root's own list, and each kind of field by itself.
    #[tokio::test]
    async fn a_role_gets_the_root_fields_its_permission_lists() {
        const ROWS: &str = "posts";
        const BY_PK: &str = "posts_by_pk";
        const COUNT: &str = "posts_aggregate";
        const STREAM: &str = "posts_stream";
        let all: &[&str] = &[ROWS, COUNT, BY_PK];
        // The subscription root has the stream beside them.
        let live: &[&str] = &[ROWS, COUNT, BY_PK, STREAM];

        let cases: &[(&str, &[&str], &[&str])] = &[
            ("", all, live),
            (
                r#", "query_root_fields": null, "subscription_root_fields": null"#,
                all,
                live,
            ),
            (r#", "query_root_fields": []"#, &[], live),
            (r#", "subscription_root_fields": []"#, all, &[]),
            (
                r#", "query_root_fields": [], "subscription_root_fields": []"#,
                &[],
                &[],
            ),
            (r#", "query_root_fields": ["select"]"#, &[ROWS], live),
            (r#", "query_root_fields": ["select_by_pk"]"#, &[BY_PK], live),
            (
                r#", "query_root_fields": ["select_aggregate"]"#,
                &[COUNT],
                live,
            ),
            (r#", "subscription_root_fields": ["select"]"#, all, &[ROWS]),
            (
                r#", "subscription_root_fields": ["select_by_pk"]"#,
                all,
                &[BY_PK],
            ),
            (
                r#", "subscription_root_fields": ["select_aggregate"]"#,
                all,
                &[COUNT],
            ),
            (
                r#", "subscription_root_fields": ["select_stream"]"#,
                all,
                &[STREAM],
            ),
            (
                r#", "query_root_fields": ["select_by_pk", "select"],
                     "subscription_root_fields": ["select_aggregate", "select_stream"]"#,
                &[ROWS, BY_PK],
                &[COUNT, STREAM],
            ),
        ];
        for (keys, query, subscription) in cases {
            let schema = schema_where_posts_are(
                &format!(r#"{{"columns": "*", "filter": {{}}, "allow_aggregations": true{keys}}}"#),
                false,
            );
            let mut found = posts_roots(&schema).await;
            let mut wanted = [query.to_vec(), subscription.to_vec()];
            found.iter_mut().for_each(|names| names.sort_unstable());
            wanted.iter_mut().for_each(|names| names.sort_unstable());
            assert_eq!(found[0], wanted[0], "query root, with {keys:?}");
            assert_eq!(found[1], wanted[1], "subscription root, with {keys:?}");
        }
    }

    /// Withheld from the roots is not withheld: the relationship is what the
    /// key leaves. And a withheld field is refused in the words a table the
    /// role cannot read is.
    #[test]
    fn a_table_with_no_root_fields_is_still_reached_through_a_relationship() {
        let schema = schema_where_posts_are(
            r#"{"columns": "*", "filter": {}, "allow_aggregations": true,
                "query_root_fields": [], "subscription_root_fields": []}"#,
            false,
        );
        let refused = |query: &str| -> Vec<String> {
            match crate::hasura::prepare(Some(&schema), query.into(), None) {
                Ok(_) => Vec::new(),
                Err((_, errors)) => errors.into_iter().map(|error| error.message).collect(),
            }
        };

        for query in [
            "{ users { id posts { id name } } }",
            "{ users { posts_aggregate { aggregate { count } nodes { id } } } }",
            "{ users(where: {posts: {name: {_eq: \"a\"}}}) { id } }",
            "subscription { users { posts { id } } }",
        ] {
            assert_eq!(refused(query), Vec::<String>::new(), "{query}");
        }
        for (query, name) in [
            ("{ posts { id } }", "posts"),
            ("{ posts_by_pk(id: 1) { id } }", "posts_by_pk"),
            (
                "{ posts_aggregate { aggregate { count } } }",
                "posts_aggregate",
            ),
            // What a table that is not there at all is answered with.
            ("{ comments { id } }", "comments"),
        ] {
            assert_eq!(
                refused(query),
                vec![format!("field '{name}' not found in type: 'query_root'")]
            );
            assert_eq!(
                refused(&format!("subscription {query}")),
                vec![format!(
                    "field '{name}' not found in type: 'subscription_root'"
                )]
            );
        }
    }

    /// The lists take away and never give: naming a field the rest of the
    /// permission withholds does not bring it back.
    #[tokio::test]
    async fn listing_a_root_field_grants_nothing_else_withheld() {
        let listed = r#""query_root_fields": ["select_aggregate", "select_by_pk"],
                        "subscription_root_fields": ["select_aggregate", "select_by_pk"]"#;
        // No `allow_aggregations`, and the key is not readable.
        let schema = schema_where_posts_are(
            &format!(r#"{{"columns": ["name"], "filter": {{}}, {listed}}}"#),
            false,
        );
        assert_eq!(
            posts_roots(&schema).await,
            [vec![], vec![]] as [Vec<String>; 2]
        );
    }

    /// A table a role may only count, with the count withheld too, leaves
    /// nothing behind and still builds.
    #[tokio::test]
    async fn a_count_alone_can_be_withheld_from_one_root() {
        let of = |keys: &str| {
            schema_where_posts_are(
                &format!(r#"{{"columns": [], "filter": {{}}, "allow_aggregations": true{keys}}}"#),
                false,
            )
        };
        let count = vec!["posts_aggregate".to_string()];
        assert_eq!(
            posts_roots(&of(r#", "query_root_fields": []"#)).await,
            [vec![], count]
        );
        let neither = of(r#", "query_root_fields": [], "subscription_root_fields": []"#);
        assert_eq!(
            posts_roots(&neither).await,
            [vec![], vec![]] as [Vec<String>; 2]
        );
        assert!(!neither.sdl().contains("posts_aggregate"));
    }

    /// `_entities` reads a row by its key, so it is not a way round a withheld
    /// `select_by_pk`.
    #[test]
    fn a_table_withheld_by_key_is_not_a_federation_entity() {
        let sdl_for = |keys: &str| {
            schema_where_posts_are(
                &format!(r#"{{"columns": "*", "filter": {{}}{keys}}}"#),
                true,
            )
            .sdl_with_options(async_graphql::SDLExportOptions::new().federation())
        };
        let keyed = "type posts @key(fields: \"id\")";
        assert!(sdl_for("").contains(keyed));
        assert!(sdl_for(r#", "query_root_fields": ["select_by_pk"]"#).contains(keyed));
        // The subscription root has no `_entities` to answer.
        assert!(sdl_for(r#", "subscription_root_fields": []"#).contains(keyed));
        let withheld = sdl_for(r#", "query_root_fields": ["select"]"#);
        assert!(withheld.contains("type posts {"), "{withheld}");
        assert!(withheld.contains("type users @key"), "{withheld}");
    }

    /// `users` has `posts`, a query function and a mutation function return
    /// rows of `posts`, and both tables have a key an upsert can name. For
    /// `reader` under this `posts` permission, or for an administrator.
    fn schema_with_every_way_to_posts(posts: Option<&str>) -> Schema {
        use postrust_core::schema_cache::{FuncVolatility, RetType, Routine};

        let mut cache = create_test_schema_cache();
        add_test_table(&mut cache, "posts");
        add_test_posts_relationship(&mut cache);
        for table in cache.tables.values_mut() {
            table
                .unique_constraints
                .push((format!("{}_pkey", table.name), vec!["id".to_string()]));
        }
        for (name, volatility) in [
            ("recent_posts", FuncVolatility::Stable),
            ("touch_posts", FuncVolatility::Volatile),
        ] {
            let routine = Routine {
                schema: "public".into(),
                name: name.into(),
                description: None,
                params: Vec::new(),
                return_type: RetType::SetOf("posts".into()),
                returns_composite: true,
                volatility,
                has_variadic: false,
                isolation_level: None,
                settings: Vec::new(),
                is_procedure: false,
                media_type: None,
                media_base_type: None,
                output_columns: Vec::new(),
            };
            cache
                .routines
                .insert(routine.qualified_identifier(), vec![routine]);
        }

        // `users` may be aggregated whatever `posts` may: it is the far side
        // of the relationship that decides, and not the side it is asked on.
        let names = crate::names::NameOverrides::parse(&format!(
            r#"{{"tables": {{
                 "public.users": {{"permissions": {{"reader": {{"select":
                    {{"columns": "*", "filter": {{}}, "allow_aggregations": true}}}}}}}},
                 "public.posts": {{"permissions": {{"reader": {}}}}}}},
                "functions": {{"public.touch_posts":
                    {{"exposed_as": "mutation", "roles": ["reader"]}}}}}}"#,
            posts.unwrap_or("{}")
        ))
        .expect("the document parses");
        let role = posts.map(|_| "reader");
        let view = match role {
            Some(role) => crate::role::cache_for_role(&cache, &names, role, false),
            None => cache,
        };
        let config = SchemaConfig {
            names: names.clone(),
            role: role.map(str::to_string),
            enable_subscriptions: true,
            ..SchemaConfig::default()
        };
        let generated = build_schema(&view, &config);
        let subscriptions = generate_subscription_fields(&view, &generated);
        build_dynamic_schema(
            &generated,
            &view,
            Some(&subscriptions),
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            role,
            &[],
        )
        .expect("the schema builds")
    }

    /// Why a request is refused before it is executed, if it is.
    fn refusals_from(schema: &Schema, query: &str) -> Vec<String> {
        match crate::hasura::prepare(Some(schema), query.into(), None) {
            Ok(_) => Vec::new(),
            Err((_, errors)) => errors.into_iter().map(|error| error.message).collect(),
        }
    }

    /// `allow_aggregations` is about the rows and not about the way to them.
    /// It used to be asked of a table's own root alone, so a role without it
    /// read the same count one level down, by a predicate, or from a function.
    #[test]
    fn a_table_that_may_not_be_aggregated_is_not_by_any_route() {
        const ROUTES: &[(&str, &str, &str)] = &[
            (
                "{ posts_aggregate { aggregate { count } } }",
                "posts_aggregate",
                "query_root",
            ),
            (
                "subscription { posts_aggregate { aggregate { count } } }",
                "posts_aggregate",
                "subscription_root",
            ),
            (
                "{ users { posts_aggregate { aggregate { count } } } }",
                "posts_aggregate",
                "users",
            ),
            (
                "{ users_aggregate { nodes { posts_aggregate { nodes { id } } } } }",
                "posts_aggregate",
                "users",
            ),
            (
                "{ users(where: {posts_aggregate: {count: {predicate: {_gt: 2}}}}) { id } }",
                "posts_aggregate",
                "users_bool_exp",
            ),
            (
                "{ recent_posts_aggregate { aggregate { max { id } } } }",
                "recent_posts_aggregate",
                "query_root",
            ),
        ];
        // The rows, which the same permission does grant.
        const ROWS: &[&str] = &[
            "{ posts { id } recent_posts { id } users { posts { id } } }",
            "{ users(where: {posts: {id: {_gt: 2}}}) { id } }",
            "{ users_aggregate { aggregate { count } } }",
            "mutation { touch_posts { id } }",
        ];

        let withheld =
            schema_with_every_way_to_posts(Some(r#"{"select": {"columns": "*", "filter": {}}}"#));
        let granted = schema_with_every_way_to_posts(Some(
            r#"{"select": {"columns": "*", "filter": {}, "allow_aggregations": true}}"#,
        ));
        let admin = schema_with_every_way_to_posts(None);

        for (query, field, on) in ROUTES {
            assert_eq!(
                refusals_from(&withheld, query),
                vec![format!("field '{field}' not found in type: '{on}'")],
                "{query}"
            );
            for schema in [&granted, &admin] {
                assert_eq!(
                    refusals_from(schema, query),
                    Vec::<String>::new(),
                    "{query}"
                );
            }
        }
        for query in ROWS {
            for schema in [&withheld, &granted, &admin] {
                assert_eq!(
                    refusals_from(schema, query),
                    Vec::<String>::new(),
                    "{query}"
                );
            }
        }
        // A function that writes has no aggregate for anybody: it would be a
        // second way to call it, and Hasura has none.
        for schema in [&withheld, &granted, &admin] {
            assert_eq!(
                refusals_from(
                    schema,
                    "mutation { touch_posts_aggregate { aggregate { count } } }"
                ),
                vec!["field 'touch_posts_aggregate' not found in type: 'mutation_root'"]
            );
        }

        // Nor is there a type left over to say what was withheld. The one
        // name that stays is the ordering, which is the next test's.
        let sdl = withheld.sdl();
        for left_over in sdl
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|word| word.starts_with("posts_aggregate"))
        {
            assert!(
                ["posts_aggregate", "posts_aggregate_order_by"].contains(&left_over),
                "{left_over} in:\n{sdl}"
            );
        }
        assert!(!sdl.contains("type posts_aggregate"), "{sdl}");
        assert!(!sdl.contains("input posts_aggregate_bool_exp"), "{sdl}");
        assert!(sdl.contains("type users_aggregate "), "{sdl}");
    }

    /// Ordering parents by an aggregate of their children does not need
    /// `allow_aggregations` in Hasura, and does not here.
    #[test]
    fn ordering_by_an_aggregate_does_not_need_leave_to_aggregate() {
        let withheld =
            schema_with_every_way_to_posts(Some(r#"{"select": {"columns": "*", "filter": {}}}"#));
        assert_eq!(
            refusals_from(
                &withheld,
                "{ users(order_by: [{posts_aggregate: {count: desc}}]) { id } }"
            ),
            Vec::<String>::new()
        );
    }

    /// Without an update permission there is no column an upsert may write,
    /// and `on_conflict` is still there to say `DO NOTHING` with. With one,
    /// the columns are the ones it names.
    #[tokio::test]
    async fn an_upsert_may_name_the_columns_the_update_permission_does() {
        const INSERT: &str = r#""select": {"columns": "*", "filter": {}},
                                "insert": {"columns": "*", "check": {}}"#;
        let updating = |columns: &str| {
            format!(r#"{{{INSERT}, "update": {{"columns": {columns}, "filter": {{}}}}}}"#)
        };
        let without = format!("{{{INSERT}}}");
        let cases = [
            (Some(without.clone()), vec![PLACEHOLDER_COLUMN]),
            (Some(updating("[]")), vec![PLACEHOLDER_COLUMN]),
            (Some(updating(r#"["name"]"#)), vec!["name"]),
            (Some(updating(r#""*""#)), vec!["id", "name"]),
            (None, vec!["id", "name"]),
        ];
        for (permission, wanted) in cases {
            let schema = schema_with_every_way_to_posts(permission.as_deref());
            let answer = schema
                .execute(r#"{ __type(name: "posts_update_column") { enumValues { name } } }"#)
                .await
                .data
                .into_json()
                .expect("introspection is JSON");
            let members: Vec<&str> = answer["__type"]["enumValues"]
                .as_array()
                .expect("the enum is there")
                .iter()
                .filter_map(|member| member["name"].as_str())
                .collect();
            assert_eq!(members, wanted, "{permission:?}");
            assert_eq!(
                refusals_from(
                    &schema,
                    "mutation { insert_posts(objects: [{id: 1}],
                        on_conflict: {constraint: posts_pkey, update_columns: []})
                        { affected_rows } }"
                ),
                Vec::<String>::new(),
                "{permission:?}"
            );
        }
        assert!(!refusals_from(
            &schema_with_every_way_to_posts(Some(&without)),
            "mutation { insert_posts(objects: [{id: 1}],
                on_conflict: {constraint: posts_pkey, update_columns: [name]})
                { affected_rows } }"
        )
        .is_empty());
    }

    /// A cache with one VOLATILE function returning rows of `users`, which is
    /// the shape `add_to_score` has in Hasura's corpus.
    fn cache_with_a_mutation_function() -> SchemaCache {
        use postrust_core::schema_cache::{FuncVolatility, RetType, Routine};

        let mut cache = create_test_schema_cache();
        let routine = Routine {
            schema: "public".into(),
            name: "add_to_score".into(),
            description: None,
            params: Vec::new(),
            return_type: RetType::SetOf("users".into()),
            returns_composite: true,
            volatility: FuncVolatility::Volatile,
            has_variadic: false,
            isolation_level: None,
            settings: Vec::new(),
            is_procedure: false,
            media_type: None,
            media_base_type: None,
            output_columns: Vec::new(),
        };
        cache
            .routines
            .insert(routine.qualified_identifier(), vec![routine]);
        cache
    }

    /// A function with side effects is not granted by permission to read the
    /// table it returns. Hasura infers a query function's permission from
    /// that select and infers nothing for a mutation, so a role never named
    /// by a function permission has no mutation root at all.
    #[test]
    fn a_mutation_function_needs_the_role_to_be_named() {
        let cache = cache_with_a_mutation_function();
        let withheld = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"permissions":
                 {"reader": {"select": {"columns": "*", "filter": {}}}}}},
                "functions": {"public.add_to_score": {"exposed_as": "mutation"}}}"#,
        )
        .unwrap();
        let granted = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"permissions":
                 {"reader": {"select": {"columns": "*", "filter": {}}}}}},
                "functions": {"public.add_to_score":
                  {"exposed_as": "mutation", "roles": ["reader"]}}}"#,
        )
        .unwrap();

        let sdl_for = |names: &crate::names::NameOverrides| {
            let view = crate::role::cache_for_role(&cache, names, "reader", false);
            let config = SchemaConfig {
                names: names.clone(),
                role: Some("reader".to_string()),
                ..SchemaConfig::default()
            };
            let generated = build_schema(&view, &config);
            build_dynamic_schema(
                &generated,
                &view,
                None,
                None,
                Arc::new(names.clone()),
                std::time::Duration::from_secs(30),
                Some("reader"),
                &[],
            )
            .expect("schema builds")
            .sdl()
        };

        let without = sdl_for(&withheld);
        assert!(
            !without.contains("add_to_score"),
            "not granted, so not there:\n{}",
            without
        );
        // And with no mutation of any kind left, there is no mutation root --
        // which is what `no mutations exist` is answered from.
        assert!(
            !without.contains("mutation: mutation_root"),
            "and no mutation root at all:\n{}",
            without
        );

        let with = sdl_for(&granted);
        assert!(
            with.contains("add_to_score"),
            "named by a function permission, so it is:\n{}",
            with
        );
    }

    /// An unrecognised role is a role that was granted nothing, not an error.
    #[test]
    fn a_role_the_document_never_names_is_granted_nothing() {
        let cache = Arc::new(create_test_schema_cache());
        let config = SchemaConfig {
            names: crate::names::NameOverrides::parse(
                r#"{"tables": {"public.users": {"permissions":
                     {"reader": {"select": {"columns": "*", "filter": {}}}}}}}"#,
            )
            .unwrap(),
            ..SchemaConfig::default()
        };
        let empty = build_ungranted_schema(&cache, &config).expect("it builds");
        let sdl = empty.sdl();
        assert!(
            sdl.contains("no_queries_available"),
            "nothing to read:\n{}",
            sdl
        );
        assert!(!sdl.contains("type users "), "and no table:\n{}", sdl);
        // A document with no permissions at all has no unrecognised roles.
        assert!(build_ungranted_schema(&cache, &SchemaConfig::default()).is_none());
    }

    /// A column the role may write and not read is in the input and not in the
    /// type. The two column sets are the point: one schema cache, two answers.
    #[test]
    fn a_column_a_role_may_set_without_seeing_is_in_the_input_alone() {
        let cache = create_test_schema_cache();
        let names = crate::names::NameOverrides::parse(
            r#"{"tables": {"public.users": {"permissions":
                 {"user": {"select": {"columns": ["id"], "filter": {}},
                           "insert": {"columns": "*", "check": {}}}}}}}"#,
        )
        .unwrap();
        let view = crate::role::cache_for_role(&cache, &names, "user", false);
        let config = SchemaConfig {
            names: names.clone(),
            role: Some("user".to_string()),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&view, &config);
        let object = &generated.object_types["users"];
        assert_eq!(
            object
                .fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id"],
            "the type shows what may be read"
        );
        assert!(
            object.writable_fields.iter().any(|f| f.name == "name"),
            "and the input keeps what may be written"
        );

        let schema = build_dynamic_schema(
            &generated,
            &view,
            None,
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            Some("user"),
            &[],
        )
        .expect("schema builds");
        let sdl = schema.sdl();
        let input = sdl
            .split("input users_insert_input")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("the insert input is registered");
        assert!(input.contains("name:"), "settable without being readable");
    }

    /// A column PostgreSQL generates always is in the row type and in no
    /// write input. It is not a permission -- no role may name it -- so the
    /// refusal belongs to the schema rather than to the database.
    #[test]
    fn a_generated_column_is_readable_and_not_writable() {
        let mut cache = create_test_schema_cache();
        cache
            .tables
            .get_mut(&postrust_core::api_request::QualifiedIdentifier::new(
                "public", "users",
            ))
            .expect("the fixture has users")
            .columns
            .get_mut("id")
            .expect("with an id")
            .always_generated = true;

        let names = crate::names::NameOverrides::default();
        let config = SchemaConfig {
            names: names.clone(),
            ..SchemaConfig::default()
        };
        let generated = build_schema(&cache, &config);
        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(names),
            std::time::Duration::from_secs(30),
            None,
            &[],
        )
        .expect("schema builds");
        let sdl = schema.sdl();

        let block = |header: &str| {
            sdl.split(header)
                .nth(1)
                .and_then(|rest| rest.split('}').next())
                .unwrap_or_else(|| panic!("{} is registered:\n{}", header, sdl))
                .to_string()
        };
        assert!(
            block("type users ").contains("id:"),
            "still readable:\n{}",
            sdl
        );
        for header in ["input users_insert_input", "input users_set_input"] {
            assert!(
                !block(header).contains("id:"),
                "{} may not name it:\n{}",
                header,
                block(header)
            );
        }
        // The table's only number was the generated column, so there is
        // nothing left to add to and no type for adding to it.
        assert!(
            !sdl.contains("users_inc_input"),
            "and nothing is left to increment:\n{}",
            sdl
        );
        assert!(
            block("input users_insert_input").contains("name:"),
            "and the rest of the table is untouched",
        );
    }

    #[test]
    fn test_create_object_type() {
        let table = create_test_table("users");
        let obj = TableObjectType::from_table(&table);
        let _gql_obj =
            create_object_type(&obj, &[], None, Vec::new(), &|_| false).expect("the type builds");
    }

    #[test]
    fn test_create_query_type() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let _query = create_query_type(
            &generated,
            "query_root",
            None,
            Arc::new(HashMap::new()),
            Arc::new(Default::default()),
        );
    }

    #[test]
    fn test_create_mutation_type() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let _mutation = create_mutation_type(
            &generated,
            "mutation_root",
            Arc::new(HashMap::new()),
            Arc::new(HashMap::new()),
            Arc::new(Default::default()),
            None,
            None,
        );
    }

    // ============================================================================
    // Scalar Tests
    // ============================================================================

    #[test]
    fn a_scalar_is_named_the_way_a_client_declares_it() {
        use crate::types::{pg_type_to_graphql, GraphQLType};

        // These names appear in the client's own queries -- `query ($x:
        // jsonb!)` names a type that has to exist under exactly that
        // spelling -- so they are asserted rather than left to the Display
        // impl.
        assert_eq!(pg_type_to_graphql("jsonb").to_string(), "jsonb");
        assert_eq!(pg_type_to_graphql("json").to_string(), "json");
        assert_eq!(pg_type_to_graphql("int8").to_string(), "bigint");
        assert_eq!(pg_type_to_graphql("numeric").to_string(), "numeric");
        assert_eq!(pg_type_to_graphql("timestamptz").to_string(), "timestamptz");
        assert_eq!(pg_type_to_graphql("timestamp").to_string(), "timestamp");
        assert_eq!(pg_type_to_graphql("uuid").to_string(), "uuid");

        // A type this server knows nothing about keeps its own name, which is
        // how a PostGIS column and a database enum both become usable.
        assert_eq!(pg_type_to_graphql("geometry").to_string(), "geometry");
        assert_eq!(
            pg_type_to_graphql("colors_enum"),
            GraphQLType::Custom("colors_enum".to_string())
        );

        // And the leaf of an array is what gets registered, not the array.
        assert_eq!(
            leaf_scalar_name(&pg_type_to_graphql("_text")),
            "String".to_string()
        );
    }

    // ============================================================================
    // Filter Input Type Tests
    // ============================================================================

    #[test]
    fn every_table_gets_a_boolean_expression() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let (inputs, _) = crate::input::bool_exp::build_inputs(
            &generated.object_types,
            &generated.relationship_fields,
        );
        let names: HashSet<String> = inputs.iter().map(|i| i.type_name().to_string()).collect();

        for table in generated.object_types.keys() {
            let expected = format!("{}_bool_exp", table);
            assert!(
                names.contains(&expected),
                "no {} among {:?}",
                expected,
                names
            );
        }
        // The scalars the fixture's columns use.
        assert!(names.contains("String_comparison_exp"));
        assert!(names.contains("Int_comparison_exp"));
    }

    #[test]
    fn a_schema_carrying_the_boolean_expressions_still_builds() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let schema = build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        );
        assert!(schema.is_ok(), "{:?}", schema.err());

        let sdl = schema.unwrap().sdl();
        assert!(
            sdl.contains("_bool_exp"),
            "no boolean expressions in:\n{}",
            sdl
        );
        assert!(sdl.contains("_and"), "no _and in the generated expressions");
    }

    // ============================================================================
    // Subscription Tests
    // ============================================================================

    #[test]
    fn test_build_schema_with_subscriptions() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig {
            enable_subscriptions: true,
            ..SchemaConfig::default()
        };
        let generated = build_schema(&cache, &config);

        // Generate subscription fields
        let sub_fields = generate_subscription_fields(&cache, &generated);
        assert!(!sub_fields.is_empty(), "Should have subscription fields");

        // Build schema with subscriptions
        let result = build_dynamic_schema(
            &generated,
            &cache,
            Some(&sub_fields),
            None,
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            None,
            &[],
        );
        assert!(result.is_ok(), "Schema with subscriptions should build");
    }

    #[test]
    fn test_subscription_field_generation() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);

        let fields = generate_subscription_fields(&cache, &generated);

        // Should have one subscription field for the users table
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "users");
        assert_eq!(fields[0].table_name, "users");
        assert_eq!(fields[0].channel_name(), "postrust_public_users");
    }

    #[test]
    fn test_create_subscription_type() {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);
        // A live query per queryable root: the subscription root mirrors the
        // query root, which is the whole contract.
        let _subscription = create_subscription_type(
            &generated,
            "subscription_root",
            None,
            Arc::new(Default::default()),
            Arc::new(Default::default()),
            std::time::Duration::from_secs(30),
            Vec::new(),
        );
    }

    /// With `tracked_only`, the schema nobody's permissions narrow has only
    /// the tables the document names, and no relationship to one it does not.
    #[tokio::test]
    async fn tracked_only_leaves_out_what_the_document_does_not_name() {
        let mut cache = create_test_schema_cache();
        add_test_table(&mut cache, "posts");
        add_test_posts_relationship(&mut cache);
        let cache = Arc::new(cache);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/nowhere")
            .unwrap();
        let state = |tracked_only| {
            let config = SchemaConfig {
                names: crate::names::NameOverrides::parse(r#"{"tables": {"public.users": {}}}"#)
                    .expect("the document parses"),
                tracked_only,
                ..SchemaConfig::default()
            };
            GraphQLState::new(pool.clone(), cache.clone(), config).expect("the state builds")
        };

        let sdl = state(false).schema.sdl();
        assert!(
            sdl.contains("type posts") && sdl.contains("posts("),
            "{sdl}"
        );

        let tracked = state(true);
        let sdl = tracked.schema.sdl();
        assert!(sdl.contains("type users"), "{sdl}");
        assert!(!sdl.contains("posts"), "{sdl}");
        // An administrator is answered from this schema like anyone else.
        let schema = tracked.schema_for(Some("admin"), false).expect("a schema");
        assert!(!schema.execute("{ posts { id } }").await.errors.is_empty());
        assert!(schema.execute("{ __typename }").await.errors.is_empty());
    }

    // ============================================================================
    // Schema extensions
    // ============================================================================

    /// Adds what it is told to, to the roles it is told to.
    struct Adds {
        query: &'static [&'static str],
        mutation: &'static [&'static str],
        types: &'static [&'static str],
        /// `None`: every schema. Otherwise only that role's.
        only: Option<&'static str>,
    }

    impl Adds {
        fn query(names: &'static [&'static str]) -> Self {
            Adds {
                query: names,
                mutation: &[],
                types: &[],
                only: None,
            }
        }
    }

    impl crate::extension::SchemaExtension for Adds {
        fn name(&self) -> &str {
            "adds"
        }

        fn extend(
            &self,
            scope: crate::extension::Scope<'_>,
            schema: &mut crate::extension::SchemaExtender,
        ) -> Result<(), String> {
            if self.only.is_some() && self.only != scope.role {
                return Ok(());
            }
            let constant = |name: &'static str| {
                crate::extension::RootField::new(name, TypeRef::named_nn(TypeRef::STRING), |_| {
                    FieldFuture::new(async { Ok(Some(async_graphql::Value::from("added"))) })
                })
            };
            for name in self.query {
                schema.query_field(constant(name));
            }
            for name in self.mutation {
                schema.mutation_field(constant(name));
            }
            for name in self.types {
                schema.register(async_graphql::dynamic::Scalar::new(*name));
            }
            Ok(())
        }
    }

    /// A configuration where `reader` may read `users` and write nothing.
    fn config_extended_by(extension: Adds) -> SchemaConfig {
        let mut config = SchemaConfig {
            names: crate::names::NameOverrides::parse(
                r#"{"tables": {"public.users": {"permissions": {"reader": {"select":
                    {"columns": "*", "filter": {}}}}}}}"#,
            )
            .expect("the document parses"),
            ..SchemaConfig::default()
        };
        config.extensions.push(Arc::new(extension));
        config
    }

    /// The unrestricted schema with one extension.
    fn extended(extension: Adds) -> Result<Schema, GraphQLError> {
        let cache = create_test_schema_cache();
        let config = SchemaConfig::default();
        let generated = build_schema(&cache, &config);
        let extensions: Vec<Arc<dyn crate::extension::SchemaExtension>> = vec![Arc::new(extension)];
        build_dynamic_schema(
            &generated,
            &cache,
            None,
            None,
            Arc::new(config.names.clone()),
            std::time::Duration::from_secs(30),
            None,
            &extensions,
        )
    }

    #[tokio::test]
    async fn an_extension_adds_a_query_field_that_answers() {
        let schema = extended(Adds::query(&["hello"])).expect("the schema builds");
        let answer = schema.execute("{ hello }").await;
        assert!(answer.errors.is_empty(), "{:?}", answer.errors);
        assert_eq!(
            answer.data.into_json().unwrap(),
            serde_json::json!({"hello": "added"})
        );
        // And what was there is still there.
        assert!(schema.sdl().contains("users("), "{}", schema.sdl());
    }

    /// The point of the check: a table's root cannot be replaced by a field
    /// that answers without the table's permissions.
    #[test]
    fn an_extension_cannot_replace_a_root_field() {
        for taken in ["users", "users_by_pk", "users_aggregate"] {
            let leaked: &'static [&'static str] = Box::leak(Box::new([taken]));
            let refused = extended(Adds::query(leaked)).err();
            let said = refused.map(|e| e.to_string()).unwrap_or_default();
            assert!(
                said.contains(taken) && said.contains("already has"),
                "{taken}: {said}"
            );
        }
        let refused = extended(Adds {
            mutation: &["insert_users"],
            ..Adds::query(&[])
        })
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(refused.contains("insert_users"), "{refused}");
    }

    #[test]
    fn an_extension_cannot_replace_a_type() {
        for taken in ["users", "users_bool_exp", "query_root", "String"] {
            let leaked: &'static [&'static str] = Box::leak(Box::new([taken]));
            let refused = extended(Adds {
                types: leaked,
                ..Adds::query(&[])
            })
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
            assert!(refused.contains("already has"), "{taken}: {refused}");
        }
    }

    #[test]
    fn two_additions_of_one_name_are_refused() {
        let refused = extended(Adds::query(&["hello", "hello"]))
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(refused.contains("hello"), "{refused}");
    }

    /// A role that may write nothing has no mutation root until an extension
    /// gives it a field to put there.
    #[tokio::test]
    async fn a_mutation_field_makes_the_root_it_needs() {
        let cache = Arc::new(create_test_schema_cache());
        let config = config_extended_by(Adds {
            mutation: &["send"],
            ..Adds::query(&[])
        });
        let schemas = build_role_schemas(&cache, &config).expect("the schemas build");
        let schema = &schemas[&("reader".to_string(), false)];
        let answer = schema.execute("mutation { send }").await;
        assert!(answer.errors.is_empty(), "{:?}", answer.errors);
        // Nothing of the table's came with it.
        assert!(!schema.sdl().contains("insert_users"), "{}", schema.sdl());
    }

    /// What an extension adds for one role, only that role has -- and a role
    /// nobody named has nothing, whatever an extension would add for it.
    #[tokio::test]
    async fn an_extension_decides_per_role_and_never_for_an_unnamed_one() {
        let cache = Arc::new(create_test_schema_cache());

        let config = config_extended_by(Adds {
            only: Some("reader"),
            ..Adds::query(&["hello"])
        });
        let schemas = build_role_schemas(&cache, &config).expect("the schemas build");
        let reader = &schemas[&("reader".to_string(), false)];
        assert!(reader.execute("{ hello }").await.errors.is_empty());

        let config = config_extended_by(Adds {
            only: Some("somebody_else"),
            ..Adds::query(&["hello"])
        });
        let schemas = build_role_schemas(&cache, &config).expect("the schemas build");
        let reader = &schemas[&("reader".to_string(), false)];
        assert!(!reader.execute("{ hello }").await.errors.is_empty());

        // Added for every scope, and still not for a role nobody named.
        let config = config_extended_by(Adds::query(&["hello"]));
        let ungranted = build_ungranted_schema(&cache, &config).expect("it builds");
        assert!(!ungranted.execute("{ hello }").await.errors.is_empty());
    }

    /// A clash in one role's schema leaves that role with nothing rather than
    /// with the schema minus the check.
    #[test]
    fn a_clash_leaves_the_role_without_a_schema() {
        let cache = Arc::new(create_test_schema_cache());
        let config = config_extended_by(Adds::query(&["users"]));
        let schemas = build_role_schemas(&cache, &config).expect("the others still build");
        assert!(!schemas.contains_key(&("reader".to_string(), false)));
    }

    /// Adds one field to the rows of `public.<table>`, answered from `requires`.
    struct OnRows {
        table: &'static str,
        name: &'static str,
        requires: &'static [&'static str],
    }

    impl crate::extension::SchemaExtension for OnRows {
        fn name(&self) -> &str {
            "on-rows"
        }

        fn extend(
            &self,
            _: crate::extension::Scope<'_>,
            schema: &mut crate::extension::SchemaExtender,
        ) -> Result<(), String> {
            schema.table_field(
                crate::extension::TableField::new(
                    "public",
                    self.table,
                    self.name,
                    TypeRef::named(TypeRef::STRING),
                    |_, row| {
                        FieldFuture::new(async move {
                            Ok(Some(async_graphql::Value::from(
                                serde_json::Value::from(
                                    row.columns()
                                        .iter()
                                        .map(|(name, value)| format!("{name}={value}"))
                                        .collect::<Vec<_>>(),
                                )
                                .to_string(),
                            )))
                        })
                    },
                )
                .requires(self.requires.iter().copied()),
            );
            Ok(())
        }
    }

    fn with_row_field(field: OnRows, permissions: &str) -> (Arc<SchemaCache>, SchemaConfig) {
        let mut config = SchemaConfig {
            names: crate::names::NameOverrides::parse(permissions).expect("the document parses"),
            ..SchemaConfig::default()
        };
        config.extensions.push(Arc::new(field));
        (Arc::new(create_test_schema_cache()), config)
    }

    fn unrestricted(cache: &SchemaCache, config: &SchemaConfig) -> Result<Schema, GraphQLError> {
        build_dynamic_schema(
            &build_schema(cache, config),
            cache,
            None,
            None,
            Arc::new(config.names.clone()),
            std::time::Duration::from_secs(30),
            None,
            &config.extensions.0,
        )
    }

    /// The lines of one type in a schema's SDL.
    fn type_in(schema: &Schema, name: &str) -> String {
        let sdl = schema.sdl();
        let start = sdl
            .find(&format!("type {name} {{"))
            .unwrap_or_else(|| panic!("no type {name} in {sdl}"));
        let end = sdl[start..].find("\n}").expect("the type ends");
        sdl[start..start + end].to_string()
    }

    /// Adds one subscription field, which counts to two.
    struct Streams(&'static str);

    impl crate::extension::SchemaExtension for Streams {
        fn name(&self) -> &str {
            "streams"
        }

        fn extend(
            &self,
            _: crate::extension::Scope<'_>,
            schema: &mut crate::extension::SchemaExtender,
        ) -> Result<(), String> {
            schema.subscription_field(crate::extension::SubscriptionRootField::new(
                self.0,
                TypeRef::named_nn(TypeRef::INT),
                |_| {
                    SubscriptionFieldFuture::new(async {
                        Ok(futures::stream::iter([1, 2].map(|n| {
                            Ok::<_, async_graphql::Error>(async_graphql::Value::from(n))
                        })))
                    })
                },
            ));
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_extension_adds_a_subscription_field() {
        use futures::StreamExt;
        let build = |name, subscriptions: bool| {
            let mut config = SchemaConfig::default();
            config.extensions.push(Arc::new(Streams(name)));
            let cache = create_test_schema_cache();
            let generated = build_schema(&cache, &config);
            let fields = generate_subscription_fields(&cache, &generated);
            build_dynamic_schema(
                &generated,
                &cache,
                subscriptions.then_some(fields.as_slice()),
                None,
                Arc::new(config.names.clone()),
                std::time::Duration::from_secs(30),
                None,
                &config.extensions.0,
            )
        };

        let schema = build("ticks", true).expect("the schema builds");
        assert!(type_in(&schema, "subscription_root").contains("ticks: Int!"));
        let answers: Vec<_> = schema
            .execute_stream("subscription { ticks }")
            .map(|response| response.data.into_json().unwrap())
            .collect()
            .await;
        assert_eq!(
            answers,
            [
                serde_json::json!({"ticks": 1}),
                serde_json::json!({"ticks": 2})
            ]
        );

        // Not in place of a table's.
        let refused = match build("users", true) {
            Err(refused) => refused.to_string(),
            Ok(_) => panic!("a clash was not refused"),
        };
        assert!(
            refused.contains("subscription field \"users\""),
            "{refused}"
        );
        // And with no subscription root, left out rather than refused.
        let without = build("ticks", false).expect("the schema builds");
        assert!(!without.sdl().contains("ticks"));
    }

    const READS_ALL: &str = r#"{"tables": {"public.users": {"permissions": {"reader": {"select":
        {"columns": "*", "filter": {}}}}}}}"#;

    #[test]
    fn an_extension_adds_a_field_to_a_tables_rows() {
        let field = || OnRows {
            table: "users",
            name: "badge",
            requires: &["id"],
        };
        let (cache, config) = with_row_field(field(), "{}");
        let schema = unrestricted(&cache, &config).expect("the unrestricted schema builds");
        assert!(type_in(&schema, "users").contains("badge: String"));

        let (cache, config) = with_row_field(field(), READS_ALL);
        let schemas = build_role_schemas(&cache, &config).expect("the schemas build");
        let reader = &schemas[&("reader".to_string(), false)];
        assert!(type_in(reader, "users").contains("badge: String"));
    }

    /// The field is a function of the columns it requires, so a role that may
    /// not read one of them is not answered it -- and keeps the rest of its
    /// schema, since nothing is wrong with how the field was declared.
    #[test]
    fn a_role_that_cannot_read_what_a_row_field_requires_does_not_get_it() {
        let (cache, config) = with_row_field(
            OnRows {
                table: "users",
                name: "badge",
                requires: &["id", "name"],
            },
            r#"{"tables": {"public.users": {"permissions": {
                "reader": {"select": {"columns": ["id"], "filter": {}}},
                "writer": {"insert": {"columns": "*", "check": {}}}
            }}}}"#,
        );
        let schemas = build_role_schemas(&cache, &config).expect("the schemas build");
        let reader = &schemas[&("reader".to_string(), false)];
        let users = type_in(reader, "users");
        assert!(users.contains("id") && !users.contains("badge"), "{users}");
        // A role with no type for the table at all is also just left without.
        assert!(schemas.contains_key(&("writer".to_string(), false)));
    }

    #[test]
    fn a_row_field_that_could_never_be_answered_is_refused() {
        for (field, said) in [
            // The name of a column.
            (("users", "name", &["id"][..]), "already has"),
            (("users", "__badge", &["id"][..]), "reserved"),
            (
                ("users", "badge", &["no_such_column"][..]),
                "no_such_column",
            ),
            (("no_such_table", "badge", &[][..]), "has no type for"),
        ] {
            let (table, name, requires) = field;
            let (cache, config) = with_row_field(
                OnRows {
                    table,
                    name,
                    requires,
                },
                "{}",
            );
            let refused = unrestricted(&cache, &config)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                refused.contains(said) && refused.contains("on-rows"),
                "{name}: {refused}"
            );
        }
    }
}

/// One step of a JSON path: a key of an object or an index of an array.
#[derive(Debug, PartialEq, Eq)]
enum PathStep {
    Key(String),
    Index(usize),
}

/// Read one part of a document, by the path spelling Hasura accepts.
///
/// `column(path: "objs[0]['你好']")` -- an optional leading `$`, then keys
/// written bare or after a dot, and indices or quoted keys written in
/// brackets. A step that names something the document does not have is null,
/// which is what `#>` answers to the same path.
fn walk_json_path(value: &Value, path: &str) -> Result<Value, async_graphql::Error> {
    let mut at = value;
    for step in parse_json_path(path)? {
        let next = match (&step, at) {
            (PathStep::Key(key), Value::Object(map)) => map.get(key.as_str()),
            (PathStep::Index(index), Value::List(items)) => items.get(*index),
            // An index of an object or a key of an array reads nothing, and so
            // does anything asked of a scalar.
            _ => None,
        };
        match next {
            Some(next) => at = next,
            None => return Ok(Value::Null),
        }
    }
    Ok(at.clone())
}

/// A path whose bracket never closes: written wrong rather than written oddly.
fn unclosed_bracket(path: &str) -> async_graphql::Error {
    let message = format!("\"{}\" is not a JSON path: a bracket is never closed", path);
    validation_error(&message)
}

/// Parse the path spelling Hasura accepts into its steps.
///
/// Deliberately tolerant about separators, because the corpus writes the same
/// path four ways: `objs[0]["x"]`, `objs[0].["x"]`, `objs.[0].["x"]` and
/// `.objs[0]['x']` all name one thing. What is not tolerated is a bracket that
/// never closes, which is a path the client got wrong rather than a spelling.
fn parse_json_path(path: &str) -> Result<Vec<PathStep>, async_graphql::Error> {
    let mut steps = Vec::new();
    let mut chars = path.chars().peekable();
    // `$` is the document itself, and naming it is optional.
    if chars.peek() == Some(&'$') {
        chars.next();
    }
    while let Some(&c) = chars.peek() {
        match c {
            // A separator carries no step of its own.
            '.' => {
                chars.next();
            }
            '[' => {
                chars.next();
                let quote = match chars.peek() {
                    Some(&q @ ('\'' | '"')) => {
                        chars.next();
                        Some(q)
                    }
                    _ => None,
                };
                let mut inner = String::new();
                loop {
                    let Some(c) = chars.next() else {
                        return Err(unclosed_bracket(path));
                    };
                    match (quote, c) {
                        (Some(quote), c) if c == quote => break,
                        (None, ']') => break,
                        _ => inner.push(c),
                    }
                }
                // A quoted key's closing bracket, which the quote ended before.
                if quote.is_some() {
                    match chars.next() {
                        Some(']') => {}
                        _ => return Err(unclosed_bracket(path)),
                    }
                }
                // An unquoted number is an index; anything else is a key,
                // since an object may be keyed by a word as well as a digit.
                match (quote, inner.parse::<usize>()) {
                    (None, Ok(index)) => steps.push(PathStep::Index(index)),
                    _ => steps.push(PathStep::Key(inner)),
                }
            }
            _ => {
                let mut key = String::new();
                while let Some(&c) = chars.peek() {
                    if matches!(c, '.' | '[') {
                        break;
                    }
                    key.push(c);
                    chars.next();
                }
                steps.push(PathStep::Key(key));
            }
        }
    }
    Ok(steps)
}

#[cfg(test)]
mod json_path_tests {
    use super::*;

    fn steps(path: &str) -> Vec<PathStep> {
        parse_json_path(path).expect("the path parses")
    }

    fn key(name: &str) -> PathStep {
        PathStep::Key(name.to_string())
    }

    #[test]
    fn the_document_itself_has_no_steps() {
        assert_eq!(steps("$"), vec![]);
        assert_eq!(steps(""), vec![]);
    }

    #[test]
    fn a_key_is_written_bare_or_after_a_dot() {
        assert_eq!(steps("a"), vec![key("a")]);
        assert_eq!(steps(".obj.c1"), vec![key("obj"), key("c1")]);
        assert_eq!(steps("._underscore"), vec![key("_underscore")]);
    }

    #[test]
    fn a_bracket_holds_an_index_or_a_quoted_key() {
        assert_eq!(steps("arr[0]"), vec![key("arr"), PathStep::Index(0)]);
        assert_eq!(steps("['!@#$%^']"), vec![key("!@#$%^")]);
        assert_eq!(
            steps("translations['hello world!']"),
            vec![key("translations"), key("hello world!")]
        );
    }

    /// The corpus writes one path four ways, and Hasura reads them all alike.
    #[test]
    fn a_dot_before_a_bracket_changes_nothing() {
        let expected = vec![key("objs"), PathStep::Index(0), key("\u{4f60}\u{597d}")];
        for spelling in [
            "objs[0]['\u{4f60}\u{597d}']",
            "objs[0][\"\u{4f60}\u{597d}\"]",
            "objs[0].[\"\u{4f60}\u{597d}\"]",
            "objs.[0].[\"\u{4f60}\u{597d}\"]",
        ] {
            assert_eq!(steps(spelling), expected, "{}", spelling);
        }
    }

    #[test]
    fn a_bracket_that_never_closes_is_refused() {
        assert!(parse_json_path("arr[0").is_err());
        assert!(parse_json_path("['key'").is_err());
    }

    #[test]
    fn a_step_the_document_does_not_have_reads_null() {
        let document = Value::from_json(serde_json::json!({
            "obj": {"c1": "c2"},
            "arr": [1, 2, 3],
        }))
        .expect("a document");
        let at = |path| walk_json_path(&document, path).expect("the path parses");
        assert_eq!(at(".obj.c1"), Value::String("c2".to_string()));
        assert_eq!(at("arr[1]"), Value::Number(2.into()));
        assert_eq!(at("arr[9]"), Value::Null);
        assert_eq!(at(".obj.nothing"), Value::Null);
        // An index of an object, and a key of an array: neither reads
        // anything, which is what `#>` answers.
        assert_eq!(at("obj[0]"), Value::Null);
        assert_eq!(at("arr.first"), Value::Null);
    }
}
