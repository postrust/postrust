-- What Nhost Auth (hasura-auth) needs before its first start: a login of its
-- own, the schema its migrations fill, and two extensions, which it would
-- otherwise have to be allowed to create in `public`.
CREATE ROLE nhost_auth_admin LOGIN PASSWORD :'auth_admin_password';
CREATE SCHEMA auth AUTHORIZATION nhost_auth_admin;
CREATE EXTENSION citext WITH SCHEMA public;
CREATE EXTENSION pgcrypto WITH SCHEMA public;
