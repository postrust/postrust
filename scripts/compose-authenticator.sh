#!/bin/sh
# Run by the postgres image on first start (docker-compose.yml mounts it as
# 03-authenticator.sh, after init-db.sql has created the web_* roles).
#
# Creates the login the API connects as: NOINHERIT, so it holds no privileges
# of its own and can only act after SET ROLE to one of the roles granted here.
set -eu
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
    -v pw="$AUTHENTICATOR_PASSWORD" <<'SQL'
CREATE ROLE authenticator LOGIN NOINHERIT PASSWORD :'pw';
GRANT web_anon, web_user, web_admin TO authenticator;
SQL
