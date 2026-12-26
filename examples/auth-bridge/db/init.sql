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
CREATE ROLE authenticated NOLOGIN;   -- signed in with Keycloak or GoTrue, whose
                                     -- tokens say so in their `role` claim
CREATE ROLE "user" NOLOGIN;          -- signed in with Nhost Auth, whose tokens
                                     -- have it as the Hasura default role
GRANT anon, authenticated, "user" TO authenticator;

CREATE DATABASE app_keycloak;
CREATE DATABASE app_gotrue;
CREATE DATABASE app_nhost;

-- schema.sql gives the signed-in role its grants and policies. This is its name.
\set signed_in authenticated

\connect app_keycloak
\ir /sql/schema.sql

\connect app_gotrue
\ir /sql/schema.sql
\ir /sql/gotrue.sql

\set signed_in user
\connect app_nhost
\ir /sql/schema.sql
\ir /sql/nhost.sql
