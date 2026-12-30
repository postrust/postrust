use super::*;
use crate::hasura::{role_for_token, role_from_claims, session_from_claims, TokenRole};
use crate::keys::SecretKey;
use crate::{
    authenticate, authenticate_request, token_offered, AuthFailure, AuthResult, CacheOutcome,
    ClaimFault, JwtCache, JwtError,
};
use base64::Engine;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::json;

const SECRET: &str = "a-secret-of-at-least-thirty-two-bytes!";

fn pem(name: &str, form: &str) -> String {
    let all: Value = serde_json::from_str(include_str!("../../tests/fixtures/pem.json")).unwrap();
    all[name][form].as_str().unwrap().to_string()
}

fn signing_key(name: &str) -> EncodingKey {
    let all: Value = serde_json::from_str(include_str!("../../tests/fixtures/keys.json")).unwrap();
    let der = base64::engine::general_purpose::STANDARD
        .decode(all[name]["private_der"].as_str().unwrap())
        .unwrap();
    match name {
        "rsa_a" | "rsa_b" => EncodingKey::from_rsa_der(&der),
        "ed25519" => EncodingKey::from_ed_der(&der),
        _ => EncodingKey::from_ec_der(&der),
    }
}

fn hs(claims: &Value) -> String {
    let key = EncodingKey::from_secret(SECRET.as_bytes())
        .secret_key()
        .unwrap();
    encode(&Header::new(Algorithm::HS256), claims, &key).unwrap()
}

fn signed(alg: Algorithm, key: &str, claims: &Value) -> String {
    encode(&Header::new(alg), claims, &signing_key(key)).unwrap()
}

/// The configuration of a secret with [`SECRET`] and these other fields.
fn hs_config(more: Value) -> JwtConfig {
    let mut secret = json!({"type": "HS256", "key": SECRET});
    merge(&mut secret, more);
    config(&secret)
}

fn merge(into: &mut Value, more: Value) {
    let (Value::Object(into), Value::Object(more)) = (into, more) else {
        panic!("objects");
    };
    into.extend(more);
}

fn config(secret: &Value) -> JwtConfig {
    let mut configs = parse(Some(&secret.to_string()), None).unwrap();
    assert_eq!(configs.len(), 1);
    let mut config = configs.remove(0);
    // An anonymous role, so that a refusal that fell back to it would show.
    config.anon_role = Some("anon".into());
    config
}

fn refused(secret: Value) -> String {
    match parse(Some(&secret.to_string()), None) {
        Err(e @ JwtKeyError::HasuraSecret { .. }) => {
            assert!(e.names_its_setting());
            e.to_string()
        }
        other => panic!("{secret} gave {other:?}"),
    }
}

fn bearer(token: &str, config: &JwtConfig) -> Result<AuthResult, AuthFailure> {
    authenticate_request(
        &[("authorization", format!("Bearer {token}").as_bytes())],
        config,
    )
}

/// The refusal of a token over its Hasura claims: its code and message.
fn claims_refusal(token: &Value, config: &JwtConfig) -> (&'static str, String) {
    match bearer(&hs(token), config) {
        Err(AuthFailure::HasuraClaims(e)) => (e.code, e.message),
        other => panic!("{token} gave {other:?}"),
    }
}

fn namespaced(claims: Value) -> Value {
    json!({ "sub": "u", NAMESPACE: claims })
}

fn user_claims() -> Value {
    json!({
        "x-hasura-default-role": "user",
        "x-hasura-allowed-roles": ["user", "me"],
        "x-hasura-user-id": "42",
    })
}

/// Everything that reads who the caller is says the same.
fn assert_user(auth: &AuthResult) {
    assert_eq!(role_from_claims(&auth.claims).as_deref(), Some("user"));
    assert_eq!(session_from_claims(&auth.claims)["user_id"], "42");
    assert_eq!(
        role_for_token(&auth.claims, &[("X-Hasura-Role", "me")]),
        TokenRole::Is(Some("me".into()))
    );
    assert_eq!(
        role_for_token(&auth.claims, &[("X-Hasura-Role", "admin")]),
        TokenRole::NotAllowed
    );
    assert_eq!(auth.claims[NAMESPACE]["x-hasura-user-id"], "42");
}

// ---- The key ---------------------------------------------------------------

#[test]
fn a_pem_key_verifies_its_own_algorithm_and_no_other() {
    let claims = namespaced(user_claims());
    for (kind, name, form, alg) in [
        ("RS256", "rsa_a", "public", Algorithm::RS256),
        ("RS256", "rsa_a", "certificate", Algorithm::RS256),
        ("RS256", "rsa_a", "pkcs1", Algorithm::RS256),
        ("RS384", "rsa_a", "public", Algorithm::RS384),
        ("RS512", "rsa_a", "public", Algorithm::RS512),
        ("ES256", "ec_p256", "public", Algorithm::ES256),
        ("ES256", "ec_p256", "certified_by_rsa", Algorithm::ES256),
        ("ES384", "ec_p384", "public", Algorithm::ES384),
        ("Ed25519", "ed25519", "public", Algorithm::EdDSA),
        ("EdDSA", "ed25519", "certificate", Algorithm::EdDSA),
    ] {
        let config = config(&json!({"type": kind, "key": pem(name, form)}));
        assert_user(&bearer(&signed(alg, name, &claims), &config).unwrap());

        // The same key, another algorithm of its family.
        if name == "rsa_a" {
            for other in [Algorithm::RS256, Algorithm::RS512, Algorithm::PS256] {
                if other != alg {
                    assert!(
                        matches!(
                            bearer(&signed(other, name, &claims), &config),
                            Err(AuthFailure::Jwt(JwtError::NoSuitableKey))
                        ),
                        "{kind} admitted {other:?}"
                    );
                }
            }
        }
        // The public key's text, and its bytes, as an HMAC secret: the
        // classic confusion.
        let text = pem(name, form);
        for secret in [text.as_bytes(), text.trim().as_bytes()] {
            for alg in [Algorithm::HS256, Algorithm::HS384, Algorithm::HS512] {
                let key = EncodingKey::from_secret(secret).secret_key().unwrap();
                let forged = encode(&Header::new(alg), &claims, &key).unwrap();
                assert!(matches!(
                    bearer(&forged, &config),
                    Err(AuthFailure::Jwt(JwtError::NoSuitableKey))
                ));
            }
        }
    }
}

#[test]
fn another_key_of_the_same_kind_does_not_verify() {
    let config = config(&json!({"type": "RS256", "key": pem("rsa_a", "public")}));
    assert!(matches!(
        bearer(
            &signed(Algorithm::RS256, "rsa_b", &namespaced(user_claims())),
            &config
        ),
        Err(AuthFailure::Jwt(JwtError::InvalidSignature))
    ));
    // Unsigned.
    let b64 = |v: Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string().as_bytes())
    };
    let unsigned = format!(
        "{}.{}.",
        b64(json!({"alg": "none", "typ": "JWT"})),
        b64(namespaced(user_claims()))
    );
    assert!(bearer(&unsigned, &config).is_err());
}

#[test]
fn a_kid_does_not_keep_a_token_from_the_one_key() {
    let config = config(&json!({
        "type": "RS256", "key": pem("rsa_a", "public"), "kid": "one", "signing_key": "x",
    }));
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("two".into());
    let token = encode(&header, &namespaced(user_claims()), &signing_key("rsa_a")).unwrap();
    assert_user(&bearer(&token, &config).unwrap());
}

#[test]
fn a_key_that_does_not_fit_its_type_is_refused_at_start() {
    let rsa = pem("rsa_a", "public");
    for (secret, reason) in [
        (json!({"type": "HS256", "key": rsa}), "shared secret"),
        (
            json!({"type": "HS256", "key": pem("rsa_a", "certificate")}),
            "shared secret",
        ),
        (
            json!({"type": "HS256", "key": r#"{"kty":"oct","k":"c2VjcmV0c2VjcmV0c2VjcmV0"}"#}),
            "JSON Web Key",
        ),
        (json!({"type": "ES256", "key": rsa}), "not a key for"),
        (json!({"type": "Ed25519", "key": rsa}), "not a key for"),
        (
            json!({"type": "RS256", "key": pem("ec_p256", "public")}),
            "not a key for",
        ),
        (
            json!({"type": "ES256", "key": pem("ec_p384", "public")}),
            "not a key for",
        ),
        (
            json!({"type": "RS256", "key": pem("rsa_1024", "public")}),
            "2048",
        ),
        (json!({"type": "RS256", "key": SECRET}), "no PEM block"),
        (
            json!({"type": "ES512", "key": pem("ec_p521", "public")}),
            "ES512",
        ),
        (json!({"type": "PS256", "key": rsa}), "not supported"),
        (json!({"type": "none", "key": "x"}), "not supported"),
        (json!({"type": "HS256", "key": "short"}), "at least 32"),
        (json!({"type": "HS384", "key": SECRET}), "at least 48"),
        (json!({"type": "HS512", "key": SECRET}), "at least 64"),
        (json!({"key": SECRET}), "\"type\" is needed"),
        (json!({"type": "HS256"}), "both cannot be empty"),
        (
            json!({"type": "HS256", "key": SECRET, "jwk_url": "https://x.example/"}),
            "both cannot be present",
        ),
        (json!({"jwk_url": "http://x.example/jwks"}), "plain HTTP"),
        (json!({"type": "HS256", "key": 1}), "must be a string"),
        (json!([]), "must be a JSON object"),
    ] {
        let error = refused(secret.clone());
        assert!(error.starts_with(SECRET_VARIABLE), "{error}");
        assert!(error.contains(reason), "{secret}: {error}");
        assert!(!error.contains(SECRET), "{error}");
    }
}

#[test]
fn text_that_is_not_json_is_refused_without_repeating_it() {
    for text in ["", "just-a-secret", r#"{"type":"HS256","key":"hunter2"#] {
        let error = parse(Some(text), None).unwrap_err().to_string();
        assert!(error.contains("not valid JSON"), "{error}");
        assert!(
            !error.contains("hunter2") && !error.contains("just-a"),
            "{error}"
        );
    }
}

#[test]
fn a_jwk_url_is_the_hosts_to_fetch_and_verifies_nothing_until_then() {
    let config = config(&json!({"type": "RS256", "jwk_url": "https://idp.example/jwks"}));
    assert_eq!(config.jwks_url.as_deref(), Some("https://idp.example/jwks"));
    assert!(matches!(
        bearer(&hs(&namespaced(user_claims())), &config),
        Err(AuthFailure::Jwt(JwtError::SecretMissing))
    ));
}

// ---- Where the claims are --------------------------------------------------

#[test]
fn the_default_namespace() {
    let auth = bearer(&hs(&namespaced(user_claims())), &hs_config(json!({}))).unwrap();
    assert_user(&auth);
    assert_eq!(auth.role, "anon");

    let mut config = hs_config(json!({}));
    config.role_claim_key =
        r#"."https://hasura.io/jwt/claims"."x-hasura-default-role""#.to_string();
    let auth = bearer(&hs(&namespaced(user_claims())), &config).unwrap();
    assert_eq!(auth.role, "user");
}

/// AWS Cognito's shape.
#[test]
fn a_stringified_namespace() {
    let config = hs_config(json!({"claims_format": "stringified_json"}));
    let auth = bearer(&hs(&namespaced(json!(user_claims().to_string()))), &config).unwrap();
    assert_user(&auth);

    let expecting = format!("expecting stringified json at: 'claims_namespace {NAMESPACE}'");
    for (claims, message) in [
        (json!("not json, user-content"), expecting.as_str()),
        (json!("[1]"), expecting.as_str()),
        (json!("\"twice\""), expecting.as_str()),
        (
            user_claims(),
            "expecting a string when claims_format is stringified_json",
        ),
    ] {
        assert_eq!(
            claims_refusal(&namespaced(claims), &config),
            ("jwt-invalid-claims", message.to_string())
        );
    }
    // And the other way round: a string is not read as JSON unasked.
    assert_eq!(
        claims_refusal(
            &namespaced(json!(user_claims().to_string())),
            &hs_config(json!({}))
        )
        .1,
        "expecting a json object when claims_format is json"
    );
}

#[test]
fn a_namespace_of_another_name_or_at_a_path() {
    let config = hs_config(json!({"claims_namespace": "mine"}));
    assert_user(&bearer(&hs(&json!({"mine": user_claims()})), &config).unwrap());
    assert_eq!(
        claims_refusal(&namespaced(user_claims()), &config),
        ("jwt-invalid-claims", "claims key: 'mine' not found".into())
    );

    let config = hs_config(json!({"claims_namespace_path": "$.hasura['all claims']"}));
    let token = json!({"hasura": {"all claims": user_claims()}});
    assert_user(&bearer(&hs(&token), &config).unwrap());
    assert_eq!(
        claims_refusal(&json!({"hasura": {}}), &config).1,
        "claims not found at claims_namespace_path: '$.hasura['all claims']'"
    );
    // The whole token.
    let config = hs_config(json!({"claims_namespace_path": "$"}));
    assert_user(&bearer(&hs(&user_claims()), &config).unwrap());
}

/// What the configuration does not point at is not read by anything
/// downstream either: an identity provider that lets a user write top-level
/// claims does not let them write who they are.
#[test]
fn claims_elsewhere_in_the_token_are_not_read() {
    let config = hs_config(json!({"claims_namespace": "mine"}));
    let auth = bearer(
        &hs(&json!({
            "mine": user_claims(),
            NAMESPACE: {"x-hasura-role": "admin", "x-hasura-org-id": "1"},
            "x-hasura-role": "admin",
            "X-Hasura-Org-Id": "2",
            "name": "kept",
        })),
        &config,
    )
    .unwrap();
    assert_user(&auth);
    assert_eq!(session_from_claims(&auth.claims).len(), 1);
    assert_eq!(auth.claims["name"], "kept");
}

#[test]
fn a_claims_map() {
    let config = hs_config(json!({"claims_map": {
        "x-hasura-allowed-roles": {"path": "$.roles"},
        "x-hasura-default-role": {"path": "$.roles[0]", "default": "user"},
        "X-Hasura-User-Id": {"path": "$.user.id"},
        "x-hasura-org-id": {"path": "$.org", "default": "none"},
        "x-hasura-app": "web",
    }}));
    let auth = bearer(
        &hs(&json!({"roles": ["user", "me"], "user": {"id": "42"}})),
        &config,
    )
    .unwrap();
    assert_user(&auth);
    let session = session_from_claims(&auth.claims);
    assert_eq!(session["org_id"], "none");
    assert_eq!(session["app"], "web");

    // A path with no default that finds nothing.
    assert_eq!(
        claims_refusal(&json!({"roles": ["user"]}), &config),
        (
            "jwt-invalid-claims",
            "JWT claim from claims_map, x-hasura-user-id not found".into()
        )
    );
    assert_eq!(
        claims_refusal(&json!({"user": {"id": "42"}}), &config),
        (
            "jwt-missing-role-claims",
            "JWT claim does not contain x-hasura-allowed-roles".into()
        )
    );
    // A default stands in for what is absent, not for what is wrong.
    assert_eq!(
        claims_refusal(
            &json!({"roles": ["user"], "user": {"id": "42"}, "org": null}),
            &config
        )
        .0,
        "jwt-invalid-claims"
    );
    // The namespace is not looked at.
    assert_eq!(
        claims_refusal(&namespaced(user_claims()), &config).0,
        "jwt-missing-role-claims"
    );
}

#[test]
fn a_claims_map_of_literals_gives_every_token_the_same_roles() {
    let config = hs_config(json!({"claims_map": {
        "x-hasura-allowed-roles": ["user", "me"],
        "x-hasura-default-role": "user",
        "x-hasura-user-id": {"path": "$.sub"},
    }}));
    assert_user(&bearer(&hs(&json!({"sub": "42"})), &config).unwrap());
}

#[test]
fn claims_settings_that_mean_nothing_are_refused_at_start() {
    for (more, reason) in [
        (
            json!({"claims_namespace": "a", "claims_namespace_path": "$.a"}),
            "both cannot be set",
        ),
        (json!({"claims_namespace_path": "$.a b"}), "not a JSON path"),
        (json!({"claims_format": "yaml"}), "stringified_json"),
        (json!({"claims_map": []}), "must be an object"),
        (
            json!({"claims_map": {"x-hasura-default-role": "u"}}),
            "x-hasura-allowed-roles is expected but not found",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": ["u"]}}),
            "x-hasura-default-role is expected but not found",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": "u", "x-hasura-default-role": "u"}}),
            "expected Array",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": ["u"], "x-hasura-default-role": {"default": "u"}}}),
            "\"path\"",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": ["u"], "x-hasura-default-role": {"path": "$..u"}}}),
            "not a JSON path",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": ["u"], "x-hasura-default-role": "u", "x-hasura-a": 1}}),
            "expected a string",
        ),
        (
            json!({"claims_map": {"x-hasura-allowed-roles": ["u"], "x-hasura-default-role": "u",
                "x-hasura-a": "1", "X-Hasura-A": "2"}}),
            "more than once",
        ),
    ] {
        let mut secret = json!({"type": "HS256", "key": SECRET});
        merge(&mut secret, more);
        let error = refused(secret);
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

// ---- What the claims are ---------------------------------------------------

#[test]
fn role_claims_that_are_missing_or_wrong_are_refused_in_hasuras_words() {
    let config = hs_config(json!({}));
    let with = |name: &str, value: Option<Value>| {
        let mut claims = user_claims();
        let object = claims.as_object_mut().unwrap();
        match value {
            Some(value) => object.insert(name.into(), value),
            None => object.remove(name),
        };
        claims_refusal(&namespaced(claims), &config)
    };
    assert_eq!(
        claims_refusal(&json!({"sub": "u"}), &config).1,
        format!("claims key: '{NAMESPACE}' not found")
    );
    assert_eq!(
        with(ALLOWED_ROLES, None),
        (
            "jwt-missing-role-claims",
            "JWT claim does not contain x-hasura-allowed-roles".into()
        )
    );
    assert_eq!(
        with(DEFAULT_ROLE, None),
        (
            "jwt-missing-role-claims",
            "JWT claim does not contain x-hasura-default-role".into()
        )
    );
    // The words in Hasura's own tests, for a list given as a string -- one
    // holding JSON included.
    for list in ["user", "[\"user\"]"] {
        assert_eq!(
            with(ALLOWED_ROLES, Some(json!(list))),
            (
                "jwt-invalid-claims",
                "invalid x-hasura-allowed-roles; should be a list of roles: parsing [] failed, \
                 expected Array, but encountered String"
                    .into()
            )
        );
    }
    for list in [json!([1]), json!(["user", ""]), json!(null)] {
        assert_eq!(with(ALLOWED_ROLES, Some(list)).0, "jwt-invalid-claims");
    }
    for role in [json!(""), json!(["user"]), json!(null), json!(1)] {
        assert_eq!(
            with(DEFAULT_ROLE, Some(role)),
            (
                "jwt-invalid-claims",
                "invalid x-hasura-default-role; should be a single role name".into()
            )
        );
    }
    assert_eq!(
        with(DEFAULT_ROLE, Some(json!("admin"))),
        ("access-denied", ROLE_NOT_ALLOWED.into())
    );
    assert_eq!(with(ALLOWED_ROLES, Some(json!([]))).0, "access-denied");
}

#[test]
fn session_variables_must_be_strings_and_named_once() {
    let config = hs_config(json!({}));
    for (name, value) in [
        ("x-hasura-org-id", json!(7)),
        ("x-hasura-org-id", json!(["7"])),
        ("X-HASURA-USER-ID", json!("43")),
        ("x-hasura-user_id", json!("43")),
        ("X-Hasura-Default-Role", json!("me")),
    ] {
        let mut claims = user_claims();
        claims[name] = value.clone();
        let (code, message) = claims_refusal(&namespaced(claims), &config);
        assert_eq!(code, "jwt-invalid-claims", "{name} {value}");
        assert!(
            !message.contains('"') && !message.contains("43"),
            "{message}"
        );
    }
}

/// A token's `x-hasura-role` is not the caller's role in Hasura.
#[test]
fn a_role_claim_does_not_override_the_default_role() {
    for name in ["x-hasura-role", "X-Hasura_Role"] {
        let mut claims = user_claims();
        claims[name] = json!("admin");
        let result = bearer(&hs(&namespaced(claims)), &hs_config(json!({})));
        assert_user(&result.unwrap());
    }
}

/// The functions that answer with a [`JwtError`] refuse the same tokens.
#[test]
fn the_older_functions_refuse_too() {
    let config = hs_config(json!({}));
    let header = format!("Bearer {}", hs(&json!({"role": "x"})));
    assert!(matches!(
        authenticate(Some(&header), &config),
        Err(JwtError::Claim(ClaimFault::Unparsable))
    ));
}

// ---- Audience, issuer, skew ------------------------------------------------

#[test]
fn audiences_issuer_and_skew_are_read() {
    let config = hs_config(json!({"audience": ["a", "b"], "issuer": "i", "allowed_skew": 60}));
    assert_eq!(config.audiences, ["a", "b"]);
    assert_eq!(config.allowed_skew, Some(60));
    let token = |aud: Value, iss: Value| {
        let mut claims = namespaced(user_claims());
        merge(&mut claims, json!({"aud": aud, "iss": iss}));
        bearer(&hs(&claims), &config)
    };
    for aud in [json!("a"), json!("b"), json!(["x", "b"]), json!(null)] {
        assert!(token(aud.clone(), json!("i")).is_ok(), "{aud}");
    }
    for aud in [json!("c"), json!(["x", "y"]), json!("A")] {
        assert!(matches!(
            token(aud, json!("i")),
            Err(AuthFailure::Jwt(JwtError::Claim(ClaimFault::NotInAudience)))
        ));
    }
    for iss in [json!("j"), json!(null)] {
        assert!(matches!(
            token(json!("a"), iss),
            Err(AuthFailure::Jwt(JwtError::Claim(
                ClaimFault::UnexpectedIssuer
            )))
        ));
    }
    assert_eq!(hs_config(json!({"audience": "a"})).audiences, ["a"]);
    for more in [
        json!({"audience": []}),
        json!({"audience": ""}),
        json!({"audience": [1]}),
        json!({"audience": 1}),
        json!({"issuer": ""}),
        json!({"issuer": 1}),
        json!({"allowed_skew": -1}),
        json!({"allowed_skew": 1.5}),
        json!({"allowed_skew": "60"}),
    ] {
        let mut secret = json!({"type": "HS256", "key": SECRET});
        merge(&mut secret, more);
        refused(secret);
    }
}

// ---- Where the token is ----------------------------------------------------

#[test]
fn the_header_setting() {
    for (header, location) in [
        (
            json!({"type": "Authorization"}),
            TokenLocation::Authorization,
        ),
        (
            json!({"type": "Cookie", "name": "Jwt"}),
            TokenLocation::Cookie("Jwt".into()),
        ),
        (
            json!({"type": "CustomHeader", "name": "X-Token"}),
            TokenLocation::Header("x-token".into()),
        ),
    ] {
        assert_eq!(
            hs_config(json!({ "header": header })).token_location,
            location
        );
    }
    assert_eq!(
        hs_config(json!({})).token_location,
        TokenLocation::Authorization
    );
    for header in [
        json!("Cookie"),
        json!({"type": "Cookie"}),
        json!({"type": "Cookie", "name": ""}),
        json!({"type": "Cookie", "name": "a=b"}),
        json!({"type": "CustomHeader", "name": "a b"}),
        json!({"type": "CustomHeader", "name": "Cookie"}),
        json!({"type": "CustomHeader", "name": "authorization"}),
        json!({"type": "Query", "name": "a"}),
    ] {
        refused(json!({"type": "HS256", "key": SECRET, "header": header}));
    }
}

#[test]
fn a_token_is_read_only_from_where_it_is_configured() {
    let token = hs(&namespaced(user_claims()));
    let bearer = format!("Bearer {token}");
    let cookie = format!("a=b; jwt={token}");
    let headers: [(&str, &[u8]); 3] = [
        ("authorization", bearer.as_bytes()),
        ("cookie", cookie.as_bytes()),
        ("x-token", token.as_bytes()),
    ];
    let configs = [
        hs_config(json!({})),
        hs_config(json!({"header": {"type": "Cookie", "name": "jwt"}})),
        hs_config(json!({"header": {"type": "CustomHeader", "name": "X-Token"}})),
    ];
    for (i, config) in configs.iter().enumerate() {
        assert_eq!(config.reads_cookies(), i == 1);
        for (j, header) in headers.iter().enumerate() {
            let result = authenticate_request(&[*header], config).unwrap();
            assert_eq!(token_offered(&[*header], config), i == j);
            match i == j {
                true => assert_user(&result),
                // Nothing where it looks: the anonymous caller.
                false => assert!(result.claims.is_empty()),
            }
        }
    }
}

// ---- A list of secrets -----------------------------------------------------

fn listed(secrets: Value) -> JwtConfig {
    let mut configs = parse(None, Some(&secrets.to_string())).unwrap().into_iter();
    let mut first = configs.next().unwrap();
    first.alternatives = configs
        .map(|mut config| {
            config.anon_role = Some("anon".into());
            config
        })
        .collect();
    first.anon_role = Some("anon".into());
    first
}

#[test]
fn a_list_chooses_by_place_and_issuer() {
    let config = listed(json!([
        {"type": "HS256", "key": SECRET, "issuer": "one"},
        {"type": "RS256", "key": pem("rsa_a", "public"), "issuer": "two", "claims_namespace": "mine"},
        {"type": "RS256", "key": pem("rsa_b", "public"), "issuer": "two",
         "header": {"type": "Cookie", "name": "jwt"}},
    ]));
    let from = |iss: &str| {
        let mut claims = namespaced(user_claims());
        merge(&mut claims, json!({"iss": iss, "mine": user_claims()}));
        claims
    };
    assert_user(&bearer(&hs(&from("one")), &config).unwrap());
    let second = signed(Algorithm::RS256, "rsa_a", &from("two"));
    assert_user(&bearer(&second, &config).unwrap());
    let third = format!("jwt={}", signed(Algorithm::RS256, "rsa_b", &from("two")));
    assert_user(&authenticate_request(&[("cookie", third.as_bytes())], &config).unwrap());

    // One issuer's key does not speak for another.
    assert!(matches!(
        bearer(&hs(&from("two")), &config),
        Err(AuthFailure::Jwt(JwtError::NoSuitableKey))
    ));
    // Nor for an issuer nobody named.
    assert!(matches!(
        bearer(&hs(&from("three")), &config),
        Err(AuthFailure::Jwt(JwtError::Claim(
            ClaimFault::UnexpectedIssuer
        )))
    ));
    // Two tokens, each of which would do; and one that names no issuer.
    let header = format!("Bearer {second}");
    assert!(matches!(
        authenticate_request(
            &[
                ("authorization", header.as_bytes()),
                ("cookie", third.as_bytes())
            ],
            &config
        ),
        Err(AuthFailure::Ambiguous)
    ));
    assert!(matches!(
        bearer(&hs(&namespaced(user_claims())), &config),
        Err(AuthFailure::Ambiguous)
    ));
    // None at all.
    assert_eq!(authenticate_request(&[], &config).unwrap().role, "anon");
}

/// The token cache answers for the configuration that verified, not for
/// another that would read the token's claims differently.
#[test]
fn the_cache_keeps_the_configurations_apart() {
    let config = listed(json!([
        {"type": "HS256", "key": SECRET},
        {"type": "HS256", "key": SECRET, "claims_namespace": "mine",
         "header": {"type": "Cookie", "name": "jwt"}},
    ]));
    let mut claims = namespaced(user_claims());
    claims["mine"] = json!({"x-hasura-default-role": "me", "x-hasura-allowed-roles": ["me"]});
    let token = hs(&claims);
    let bearer = format!("Bearer {token}");
    let cookie = format!("jwt={token}");
    let cache = JwtCache::new(true, 60).unwrap();
    for expected in [CacheOutcome::Miss, CacheOutcome::Hit] {
        for (header, value, role) in [
            ("authorization", &bearer, "user"),
            ("cookie", &cookie, "me"),
        ] {
            let (result, outcome) =
                cache.authenticate_request_with_outcome(&[(header, value.as_bytes())], &config);
            assert_eq!(outcome, expected);
            assert_eq!(
                role_from_claims(&result.unwrap().claims).as_deref(),
                Some(role)
            );
        }
    }
}

#[test]
fn a_list_that_could_never_choose_is_refused_at_start() {
    let one = json!({"type": "HS256", "key": SECRET});
    for (list, reason) in [
        (json!([]), "at least one"),
        (one.clone(), "at least one"),
        (json!([one, one]), "entry 2"),
        (json!([one, {"type": "HS256"}]), "entry 2"),
    ] {
        let error = parse(None, Some(&list.to_string()))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with(SECRETS_VARIABLE), "{error}");
        assert!(error.contains(reason), "{error}");
    }
    // As in Hasura, the list is the one used.
    let both = parse(Some("not json"), Some(&json!([one]).to_string())).unwrap();
    assert_eq!(both.len(), 1);
    assert!(parse(None, None).unwrap().is_empty());
}
