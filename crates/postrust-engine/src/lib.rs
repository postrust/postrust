//! The REST request pipeline of [Postrust](https://postrust.org/): an HTTP
//! request in, the response the PostgREST-dialect API gives it out.
//!
//! No web framework is involved. The server (`postrust-server`) wraps this in
//! axum, and the Lambda adapter reaches it through the server. It is meant to
//! be shared with a host that cannot run axum -- a Cloudflare Worker -- too,
//! once the database interface is driver-neutral; it does not build for wasm32
//! yet, since it still talks to PostgreSQL through sqlx. See issue #50.
//!
//! ```text
//! let response = postrust_engine::handle(&state, request).await;
//! ```

#![warn(missing_docs)]
#![allow(clippy::result_large_err)]

mod handler;
pub mod observe;
mod openapi;
mod state;

pub use handler::{
    allow, authenticate, authorization, error_response, error_response_as, error_response_for,
    handle, header_pairs,
};
pub use state::State;

use postrust_auth::jwks::{Fetch, JwksBuilder};
use postrust_auth::{Jwks, JwtConfig, JwtKeyError, JwtKeys};
use postrust_core::AppConfig;

/// The JWT configuration an [`AppConfig`] describes.
///
/// Every host builds its [`State`] from one `AppConfig`; this is how each of
/// them derives the JWT half, so the server, Lambda and the Worker cannot read
/// the same settings differently.
///
/// `HASURA_GRAPHQL_JWT_SECRET`, or the list `HASURA_GRAPHQL_JWT_SECRETS`, is
/// used where the `PGRST_JWT_*` settings it has a counterpart for are absent.
/// One that is present has to say the same thing: each decides whose tokens
/// are accepted, and of two that disagree, using either is ignoring what the
/// other was set for.
///
/// Fails when `PGRST_JWT_SECRET` is a JWK or JWKS that does not parse, or is
/// not the base64 `PGRST_JWT_SECRET_IS_BASE64` says it is; when a Hasura JWT
/// secret cannot be used, or disagrees; and when `PGRST_JWT_ROLE_CLAIM_KEY`
/// is a path that does not parse. Those are configuration errors, for a host
/// to report before it serves anything.
///
/// Keys from a URL are not here: fetching them takes an HTTP client, which is
/// the host's. A host that has one attaches them with [`jwks_builder`] and
/// [`JwtConfig::with_jwks`], for each of [`JwtConfig::all`] that has a
/// [`JwtConfig::jwks_url`].
pub fn jwt_config(config: &AppConfig) -> Result<JwtConfig, JwtKeyError> {
    postrust_auth::check_role_claim_key(&config.jwt_role_claim_key)?;
    let keys = JwtKeys::from_config(config.jwt_secret.as_deref(), config.jwt_secret_is_base64)?;

    let mut hasura = postrust_auth::hasura_jwt::parse(
        config.hasura_jwt_secret.as_deref(),
        config.hasura_jwt_secrets.as_deref(),
    )?;
    let variable = match config.hasura_jwt_secrets {
        Some(_) => postrust_auth::hasura_jwt::SECRETS_VARIABLE,
        None => postrust_auth::hasura_jwt::SECRET_VARIABLE,
    };
    for jwt in &mut hasura {
        agrees(config, keys.as_ref(), jwt, variable)?;
        jwt.role_claim_key = config.jwt_role_claim_key.clone();
        jwt.role_map = config.jwt_role_map.clone();
        jwt.anon_role = config.db_anon_role.clone();
        jwt.token_types = config.jwt_token_types.clone();
    }
    let mut hasura = hasura.into_iter();
    let Some(mut first) = hasura.next() else {
        return Ok(jwt_config_with_keys(config, keys));
    };
    first.alternatives = hasura.collect();
    Ok(first)
}

/// Check that every `PGRST_JWT_*` setting present says what a Hasura JWT
/// secret does.
fn agrees(
    config: &AppConfig,
    keys: Option<&JwtKeys>,
    hasura: &JwtConfig,
    variable: &str,
) -> Result<(), JwtKeyError> {
    let conflict = |setting: &str, field: &str| {
        Err(JwtKeyError::Conflict(format!(
            "{setting} and {variable} are both set and disagree about {field}; \
             remove one of them"
        )))
    };
    if let Some(keys) = keys {
        let same = hasura
            .keys
            .as_ref()
            .is_some_and(|theirs| theirs.current().is_within(&keys.current()));
        if !same {
            return conflict("PGRST_JWT_SECRET", "the key");
        }
    } else if config.jwt_secret_is_base64 {
        // About a secret that is not there. Hasura's is never base64, and
        // whoever set this may think it is read so.
        return conflict("PGRST_JWT_SECRET_IS_BASE64", "how the key is written");
    }
    if config.jwt_jwks_url.is_some() && config.jwt_jwks_url != hasura.jwks_url {
        return conflict("PGRST_JWT_JWKS_URL", "where the keys are (jwk_url)");
    }
    if config.jwt_aud.is_some() {
        let sorted = |mut list: Vec<String>| {
            list.sort();
            list.dedup();
            list
        };
        if sorted(config.jwt_audiences()) != sorted(hasura.audiences.clone()) {
            return conflict("PGRST_JWT_AUD", "the audience");
        }
    }
    if config.jwt_iss.is_some() && config.jwt_iss != hasura.issuer {
        return conflict("PGRST_JWT_ISS", "the issuer");
    }
    if config.jwt_allowed_skew.is_some() && config.jwt_allowed_skew != hasura.allowed_skew {
        return conflict("PGRST_JWT_ALLOWED_SKEW", "the skew (allowed_skew)");
    }
    Ok(())
}

/// As [`jwt_config`], with keys the host has already parsed, and from the
/// `PGRST_JWT_*` settings alone.
///
/// For a host that keeps parsed keys longer than one configuration lives: a
/// Worker reads its configuration on every request, and decodes a JWKS only
/// when the secret changes.
pub fn jwt_config_with_keys(config: &AppConfig, keys: Option<JwtKeys>) -> JwtConfig {
    let mut jwt = JwtConfig::default();
    jwt.keys = keys;
    jwt.audiences = config.jwt_audiences();
    jwt.issuer = config.jwt_iss.clone();
    jwt.allowed_skew = config.jwt_allowed_skew;
    jwt.token_types = config.jwt_token_types.clone();
    jwt.role_claim_key = config.jwt_role_claim_key.clone();
    jwt.role_map = config.jwt_role_map.clone();
    jwt.anon_role = config.db_anon_role.clone();
    jwt.jwks_url = config.jwt_jwks_url.clone();
    jwt
}

/// The JWKS `PGRST_JWT_JWKS_URL` names, to be fetched through `fetch`, or
/// `None` when it is not set.
///
/// `keys` are the ones parsed from `PGRST_JWT_SECRET`, which stay accepted
/// beside the fetched ones. Every host builds its [`Jwks`] here, so that the
/// URL, the refresh interval and how the two sources combine are read the
/// same way everywhere; the host adds what only it has (a store, a task).
pub fn jwks_builder(
    config: &AppConfig,
    keys: Option<&JwtKeys>,
    fetch: impl Fetch + 'static,
) -> Option<JwksBuilder> {
    let url = config.jwt_jwks_url.as_deref()?;
    Some(
        Jwks::builder(url, fetch)
            .fixed(keys)
            .refresh(std::time::Duration::from_secs(config.jwt_jwks_refresh)),
    )
}
