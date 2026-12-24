#!/usr/bin/env bash
# The walk-through in README.md, checked. Exits non-zero if any answer is not
# the expected one.
#
#   ./verify.sh keycloak | gotrue | nhost
#
# Needs bash and curl, and the profile of that name running. Safe to repeat:
# it starts by deleting the two users' own notes.
set -euo pipefail

provider=${1:-}
case "$provider" in
keycloak) IDP=http://localhost:55581 API=http://localhost:55582 ;;
gotrue) IDP=http://localhost:55583 API=http://localhost:55584 ;;
nhost) IDP=http://localhost:55585 API=http://localhost:55586 ;;
*)
    echo "usage: $0 keycloak|gotrue|nhost" >&2
    exit 2
    ;;
esac
# To check a Postrust started some other way, such as with cargo.
API=${POSTRUST_URL:-$API}

failed=0
# check NAME EXPECTED ACTUAL
check() {
    if [ "$2" = "$3" ]; then
        echo "ok   - $1"
    else
        printf 'FAIL - %s\n       expected: %s\n       got:      %s\n' "$1" "$2" "$3"
        failed=1
    fi
}
# contains NAME EXPECTED-PART ACTUAL
contains() {
    case "$3" in
    *"$2"*) echo "ok   - $1" ;;
    *)
        printf 'FAIL - %s\n       expected it to contain: %s\n       got: %s\n' "$1" "$2" "$3"
        failed=1
        ;;
    esac
}

# The value of a string field in a JSON document on stdin.
field() { sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p" | head -n 1; }

post() { curl -sS -X POST -H 'Content-Type: application/json' "$@"; }

# --- A token from the provider ----------------------------------------------
# sign_in USER: the provider's whole answer.
sign_in() {
    local email="$1@example.com" password="example-only-$1" body answer
    body="{\"email\":\"$email\",\"password\":\"$password\"}"
    case "$provider" in
    keycloak) # The users come with the imported realm.
        curl -sS "$IDP/realms/postrust/protocol/openid-connect/token" \
            -d grant_type=password -d client_id=notes-app -d scope=openid \
            -d "username=$1" -d "password=$password"
        ;;
    gotrue) # Sign up, or sign in if an earlier run did.
        answer=$(post "$IDP/signup" -d "$body")
        case "$answer" in
        *access_token*) echo "$answer" ;;
        *) post "$IDP/token?grant_type=password" -d "$body" ;;
        esac
        ;;
    nhost)
        answer=$(post "$IDP/signup/email-password" -d "$body")
        case "$answer" in
        *accessToken\":\"*) echo "$answer" ;;
        *) post "$IDP/signin/email-password" -d "$body" ;;
        esac
        ;;
    esac
}
case "$provider" in nhost) token_field=accessToken ;; *) token_field=access_token ;; esac

alice_answer=$(sign_in alice)
bob_answer=$(sign_in bob)
ALICE=$(field $token_field <<<"$alice_answer")
BOB=$(field $token_field <<<"$bob_answer")
if [ -z "$ALICE" ] || [ -z "$BOB" ]; then
    printf 'no token from %s:\n%s\n%s\n' "$IDP" "$alice_answer" "$bob_answer" >&2
    exit 1
fi
echo "ok   - $provider gave alice and bob a token each"

# --- Calls to Postrust ------------------------------------------------------
# rest TOKEN PATH [curl arguments]; an empty TOKEN sends none.
rest() {
    local token=$1 path=$2
    shift 2
    curl -sS "$API/api/$path" ${token:+-H "Authorization: Bearer $token"} "$@"
}
# gql TOKEN QUERY [curl arguments]
gql() {
    local token=$1 query=$2
    shift 2
    post "$API/v1/graphql" ${token:+-H "Authorization: Bearer $token"} \
        -d "{\"query\":\"$query\"}" "$@"
}

contains "Postrust is ready, with the provider's keys" '"jwks":true' "$(curl -sS "$API/_/ready")"

# --- Each user writes a note, and sees only their own -------------------------
for token in "$ALICE" "$BOB"; do
    rest "$token" 'notes?id=gt.0' -X DELETE >/dev/null
done

check "REST: alice writes a note; the owner is filled in" 201 \
    "$(rest "$ALICE" notes -H 'Content-Type: application/json' -d '{"body":"from alice"}' \
        -o /dev/null -w '%{http_code}')"
check "GraphQL: bob writes a note" '{"data":{"insert_notes_one":{"body":"from bob"}}}' \
    "$(gql "$BOB" 'mutation { insert_notes_one(object: {body: \"from bob\"}) { body } }')"

check "REST: alice sees only the note alice wrote" '[{"body":"from alice"}]' "$(rest "$ALICE" 'notes?select=body')"
check "REST: bob sees only the note bob wrote" '[{"body":"from bob"}]' "$(rest "$BOB" 'notes?select=body')"
check "GraphQL: alice sees only the note alice wrote" '{"data":{"notes":[{"body":"from alice"}]}}' \
    "$(gql "$ALICE" '{ notes { body } }')"
check "GraphQL: bob sees only the note bob wrote" '{"data":{"notes":[{"body":"from bob"}]}}' \
    "$(gql "$BOB" '{ notes { body } }')"

# --- Without a token ----------------------------------------------------------
check "REST: anonymous sees public notes only" '[{"body":"welcome"}]' "$(rest '' 'notes?select=body')"
check "GraphQL: anonymous sees public notes only" '{"data":{"notes":[{"body":"welcome"}]}}' \
    "$(gql '' '{ notes { body } }')"
contains "GraphQL: anonymous has no owner column" "'owner' not found in type: 'notes'" \
    "$(gql '' '{ notes { owner } }')"
check "REST: anonymous may not read the owner column" 401 \
    "$(rest '' 'notes?select=id,owner' -o /dev/null -w '%{http_code}')"
check "REST: anonymous has to name the columns" 401 "$(rest '' notes -o /dev/null -w '%{http_code}')"
check "REST: anonymous cannot write" 401 \
    "$(rest '' notes -H 'Content-Type: application/json' -d '{"body":"x"}' -o /dev/null -w '%{http_code}')"

# --- What a signed-in user may not write --------------------------------------
check "REST: alice may not publish a note" 403 \
    "$(rest "$ALICE" notes -H 'Content-Type: application/json' -d '{"body":"x","is_public":true}' \
        -o /dev/null -w '%{http_code}')"
check "REST: alice may not write a note as somebody else" 403 \
    "$(rest "$ALICE" notes -H 'Content-Type: application/json' \
        -d '{"body":"x","owner":"00000000-0000-0000-0000-000000000000"}' \
        -o /dev/null -w '%{http_code}')"

# --- What a caller cannot claim -----------------------------------------------
check "GraphQL: X-Hasura-User-Id beside a token is ignored" '{"data":{"notes":[{"body":"from alice"}]}}' \
    "$(gql "$ALICE" '{ notes { body } }' -H 'X-Hasura-User-Id: 00000000-0000-0000-0000-000000000000')"
contains "GraphQL: a role the token does not list is refused" \
    'Your requested role is not in allowed roles' \
    "$(gql "$ALICE" '{ notes { body } }' -H 'X-Hasura-Role: admin')"
contains "GraphQL: a wrong admin secret is refused" 'invalid x-hasura-admin-secret' \
    "$(gql "$ALICE" '{ notes { body } }' -H 'X-Hasura-Admin-Secret: guess')"

# One character of the signature changed. Not the last, whose low bits are
# padding.
at=$((${#ALICE} - 10))
[ "${ALICE:at:1}" = A ] && other=B || other=A
TAMPERED=${ALICE:0:at}$other${ALICE:at+1}
contains "REST: a tampered token is refused" '"code":"PGRST301"' "$(rest "$TAMPERED" notes)"
contains "GraphQL: a tampered token is refused" 'invalid-jwt' "$(gql "$TAMPERED" '{ notes { body } }')"

if [ "$provider" = keycloak ]; then
    # Signed by the same key, and not meant for an API.
    contains "REST: Keycloak's ID token is refused, by its audience" 'JWT not in audience' \
        "$(rest "$(field id_token <<<"$alice_answer")" notes)"
    # bob has the `editor` role in Keycloak, and alice does not.
    count='{ notes_aggregate { aggregate { count } } }'
    check "GraphQL: bob asks to be an editor, who may count" \
        '{"data":{"notes_aggregate":{"aggregate":{"count":1}}}}' \
        "$(gql "$BOB" "$count" -H 'X-Hasura-Role: editor')"
    contains "GraphQL: alice may not be an editor" 'Your requested role is not in allowed roles' \
        "$(gql "$ALICE" "$count" -H 'X-Hasura-Role: editor')"
fi

if [ "$failed" -ne 0 ]; then
    echo "$provider: some checks failed" >&2
    exit 1
fi
echo "$provider: every check passed"
