"""What setup.py and diff.py share: talking to the two servers."""

import json
import pathlib
import urllib.error
import urllib.request

FIXTURE = (
    pathlib.Path(__file__).resolve().parents[2]
    / "crates/postrust-hasura-metadata/tests/fixtures/real-hasura"
)


def post(url, body, headers=None, timeout=60):
    """POST JSON; `(status, parsed body)`, whatever the status."""
    request = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as reply:
            status, text = reply.status, reply.read()
    except urllib.error.HTTPError as refused:
        status, text = refused.code, refused.read()
    try:
        # Numbers are kept as they were written: 1000.10 and 1000.1 are not
        # the same answer, and a float would round a bigint.
        return status, json.loads(text, parse_float=Written, parse_int=int)
    except ValueError:
        return status, {"unreadable": text.decode("utf-8", "replace")}


class Written(str):
    """A JSON number with a point or exponent, as it was spelt."""


class Hasura:
    """The administrator's side of a Hasura: metadata and SQL."""

    def __init__(self, url, secret):
        self.url = url.rstrip("/")
        self.headers = {"X-Hasura-Admin-Secret": secret}

    def metadata(self, kind, args):
        status, body = post(
            f"{self.url}/v1/metadata", {"type": kind, "args": args}, self.headers
        )
        if status != 200:
            raise SystemExit(f"{kind} was refused: {json.dumps(body, indent=2)}\n{args}")
        return body

    def sql(self, sql, read_only=False):
        status, body = post(
            f"{self.url}/v2/query",
            {
                "type": "run_sql",
                "args": {
                    "source": "default",
                    "sql": sql,
                    "cascade": False,
                    "read_only": read_only,
                    # A seed changes rows and never the schema, and rebuilding
                    # the schema cache for each would take most of the run.
                    "check_metadata_consistency": False,
                },
            },
            self.headers,
        )
        if status != 200:
            raise SystemExit(f"SQL was refused: {json.dumps(body, indent=2)}")
        return body.get("result")
