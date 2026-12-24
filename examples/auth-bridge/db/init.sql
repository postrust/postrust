-- Run once by the postgres image, as the superuser, on an empty volume.
-- One database per provider, because GoTrue and Nhost Auth each want a schema
-- named `auth`. Passwords come from the container's environment (.env).
\set ON_ERROR_STOP on
\getenv authenticator_password AUTHENTICATOR_PASSWORD
\getenv auth_admin_password AUTH_ADMIN_PASSWORD

-- The login Postrust uses. NOINHERIT: it has no privileges of its own, and
-- can only become the roles granted to it below.
CREATE ROLE authenticator LOGIN NOINHERIT PASSWORD :'authenticator_password';

-- What requests run as.
CREATE ROLE anon NOLOGIN;            -- no token
CREATE ROLE authenticated NOLOGIN;   -- a token whose `role` claim says so
CREATE ROLE nhost_request NOLOGIN;   -- every request behind Nhost Auth, whose
                                     -- tokens name no database role
GRANT anon, authenticated, nhost_request TO authenticator;

CREATE DATABASE app_keycloak;
CREATE DATABASE app_gotrue;
CREATE DATABASE app_nhost;

\connect app_keycloak
\ir /sql/schema.sql

\connect app_gotrue
\ir /sql/schema.sql
\ir /sql/gotrue.sql

\connect app_nhost
\ir /sql/schema.sql
\ir /sql/nhost.sql
