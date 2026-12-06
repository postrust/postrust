#!/bin/bash
# Postrust Test Script
# Runs tests with Docker PostgreSQL

set -e

# docker-compose.yml reads its credentials from .env (see .env.example).
if [ ! -f .env ]; then
    echo "No .env: copy .env.example to .env and fill it in first." >&2
    exit 1
fi
set -a
. ./.env
set +a

echo "==> Starting PostgreSQL..."
docker-compose up -d postgres

echo "==> Waiting for PostgreSQL to be ready..."
# `-h 127.0.0.1` forces a TCP check: the official image's temporary
# initialisation server listens on the unix socket only, so a socket-based
# check can pass before the real server is up.
until docker-compose exec -T postgres pg_isready -h 127.0.0.1 -U postgres -d postrust_test; do
    echo "Waiting for database..."
    sleep 2
done

echo "==> PostgreSQL is ready!"

echo "==> Loading schema and fixtures..."
export PGPASSWORD="$POSTGRES_PASSWORD"
for f in scripts/init-db.sql scripts/test-fixtures.sql; do
    docker-compose exec -T postgres psql -q -v ON_ERROR_STOP=1 -U postgres -d postrust_test < "$f"
done

# The image runs /docker-entrypoint-initdb.d only on a fresh volume, so apply
# the (idempotent) authenticator setup here too. It reads POSTGRES_USER,
# POSTGRES_DB and AUTHENTICATOR_PASSWORD from the container's environment.
echo "==> Setting up the authenticator role..."
docker-compose exec -T postgres sh /docker-entrypoint-initdb.d/03-authenticator.sh

export DATABASE_URL="postgres://postgres:${POSTGRES_PASSWORD}@localhost:5432/postrust_test"

echo "==> Running tests..."
cargo test --all

# Tests that need a live database are marked #[ignore] so that `cargo test`
# passes without one; run them explicitly now that PostgreSQL is up.
echo "==> Running database-backed tests..."
cargo test --all -- --ignored

echo "==> Tests completed!"

# Optional: Stop PostgreSQL after tests
# docker-compose down
