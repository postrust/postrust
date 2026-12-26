#!/usr/bin/env python3
"""Take out of postrust-server's manifest what crates.io would refuse.

`postrust-hasura-metadata` is not published, and cargo refuses to publish a
crate that depends on one that is not there, an optional dependency included.
So the published `postrust-server` goes without the `hasura-metadata` feature.
A build from this repository has it.

.github/workflows/release.yml runs this just before `cargo publish`, in a
checkout nobody commits from, and then lets cargo write Cargo.lock again. Goes
away once the crate is published.
"""

import pathlib
import re
import sys

MANIFEST = pathlib.Path(__file__).parent.parent / "crates/postrust-server/Cargo.toml"

text = MANIFEST.read_text(encoding="utf-8")
for line in (r"hasura-metadata = \[.*\]", r"postrust-hasura-metadata = \{.*\}"):
    text, found = re.subn(rf"^{line}\n", "", text, flags=re.MULTILINE)
    if found != 1:
        sys.exit(f"error: expected one line matching `{line}` in {MANIFEST}, found {found}")
MANIFEST.write_text(text, encoding="utf-8")
