-- What GoTrue (Supabase Auth) needs before its first start: a login of its
-- own, which owns the schema its migrations fill, and a `service_role` its
-- migrations grant to.
CREATE ROLE service_role NOLOGIN;
CREATE ROLE supabase_auth_admin LOGIN NOINHERIT CREATEROLE PASSWORD :'auth_admin_password';
CREATE SCHEMA auth AUTHORIZATION supabase_auth_admin;
GRANT CREATE ON DATABASE app_gotrue TO supabase_auth_admin;
ALTER ROLE supabase_auth_admin SET search_path = auth;

-- GoTrue's custom access token hook: called with the claims of every token it
-- is about to sign, and answers with the ones to sign. GoTrue's own claims
-- (`sub`, `role`, ...) are enough for REST; the Hasura namespace is what
-- GraphQL's permissions read.
CREATE FUNCTION app.custom_access_token_hook(event jsonb) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    SELECT jsonb_set(event, '{claims,https://hasura.io/jwt/claims}', jsonb_build_object(
        'x-hasura-default-role', 'user',
        'x-hasura-allowed-roles', jsonb_build_array('user'),
        'x-hasura-user-id', event ->> 'user_id'
    ))
$$;
REVOKE EXECUTE ON FUNCTION app.custom_access_token_hook FROM PUBLIC;
GRANT USAGE ON SCHEMA app TO supabase_auth_admin;
GRANT EXECUTE ON FUNCTION app.custom_access_token_hook TO supabase_auth_admin;
