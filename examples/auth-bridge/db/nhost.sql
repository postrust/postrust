-- What Nhost Auth (hasura-auth) needs before its first start: a login of its
-- own, the schema its migrations fill, and two extensions, which it would
-- otherwise have to be allowed to create in `public`.
CREATE ROLE nhost_auth_admin LOGIN PASSWORD :'auth_admin_password';
CREATE SCHEMA auth AUTHORIZATION nhost_auth_admin;
CREATE EXTENSION citext WITH SCHEMA public;
CREATE EXTENSION pgcrypto WITH SCHEMA public;

-- Nhost Auth's tokens name no database role, so Postrust runs every request,
-- signed in or not, as PGRST_DB_ANON_ROLE. Here that is `nhost_request`, and
-- its policies tell the two apart by whether there is a user.
CREATE POLICY request_read ON public.notes FOR SELECT TO nhost_request
    USING (owner = app.user_id() OR (app.user_id() IS NULL AND is_public));
CREATE POLICY request_insert ON public.notes FOR INSERT TO nhost_request
    WITH CHECK (owner = app.user_id());
CREATE POLICY request_delete ON public.notes FOR DELETE TO nhost_request
    USING (owner = app.user_id());
GRANT SELECT, INSERT, DELETE ON public.notes TO nhost_request;
