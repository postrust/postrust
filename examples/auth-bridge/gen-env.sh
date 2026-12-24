#!/usr/bin/env bash
# Write .env: random passwords and signing keys for this example, so that none
# are in the repository. Needs openssl. Git ignores .env.
set -euo pipefail
cd "$(dirname "$0")"
if [ -e .env ]; then
    echo ".env exists; delete it to make new secrets (and 'docker compose down -v'," >&2
    echo "since the database keeps the passwords it was created with)" >&2
    exit 1
fi
umask 077

hex() { openssl rand -hex 32; }
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }

# GoTrue signs with a private JWK. In the DER of a P-256 key, the private
# number is 32 bytes from offset 7, and x and y are the last 64.
der() { printf '%s\n' "$ec" | openssl ec -outform DER 2>/dev/null; }
ec=$(openssl ecparam -name prime256v1 -genkey -noout)
d=$(der | tail -c +8 | head -c 32 | b64url)
x=$(der | tail -c 64 | head -c 32 | b64url)
y=$(der | tail -c 32 | b64url)
kid=example-$(openssl rand -hex 4)
gotrue_keys='[{"kty":"EC","crv":"P-256","alg":"ES256","use":"sig","key_ops":["sign","verify"],"kid":"'$kid'","x":"'$x'","y":"'$y'","d":"'$d'"}]'

# Nhost Auth signs with an RSA key, given as PEM inside JSON.
one_line() { awk '{ sub(/\r$/, ""); printf "%s\\n", $0 }'; }
rsa=$(openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 2>/dev/null)
private=$(printf '%s\n' "$rsa" | one_line)
public=$(printf '%s\n' "$rsa" | openssl pkey -pubout | one_line)
nhost_jwt='{"type":"RS256","kid":"'$kid'","key":"'$public'","signing_key":"'$private'"}'

cat > .env <<ENV
# Made by gen-env.sh for this example. Do not commit it, and do not reuse it
# for anything that is not this example.
POSTGRES_PASSWORD=$(hex)
AUTHENTICATOR_PASSWORD=$(hex)
AUTH_ADMIN_PASSWORD=$(hex)
PGRST_HASURA_ADMIN_SECRET=$(hex)
KEYCLOAK_ADMIN_PASSWORD=$(hex)
GOTRUE_JWT_SECRET=$(hex)
GOTRUE_JWT_KEYS='$gotrue_keys'
NHOST_ENCRYPTION_KEY=$(hex)
NHOST_JWT_SECRET='$nhost_jwt'
ENV
echo "wrote .env"
