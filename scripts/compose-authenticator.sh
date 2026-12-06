#!/bin/sh
# Run by the postgres image on first start (docker-compose.yml mounts it as
# 03-authenticator.sh, after init-db.sql has created the web_* roles), and
# again by scripts/test.sh against a running container, so a data volume
# created before this script existed still gets the role.
#
# Creates the login the API connects as: NOINHERIT, so it holds no privileges
# of its own and can only act after SET ROLE to one of the roles granted here.
# Safe to re-run: an existing role is reset to LOGIN NOINHERIT and given the
# current AUTHENTICATOR_PASSWORD. (psql does not interpolate :'pw' inside a
# DO $$ block, hence \gexec for the conditional CREATE.)
set -eu
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
    -v pw="$AUTHENTICATOR_PASSWORD" <<'SQL'
SELECT format('CREATE ROLE authenticator LOGIN NOINHERIT PASSWORD %L', :'pw')
WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'authenticator') \gexec
ALTER ROLE authenticator LOGIN NOINHERIT PASSWORD :'pw';
GRANT web_anon, web_user, web_admin TO authenticator;
SQL
