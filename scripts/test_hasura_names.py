#!/usr/bin/env python3
"""
Tests of what scripts/hasura-names.py writes down of session arguments and
`backend_only`.

    python scripts/test_hasura_names.py

Needs PyYAML and nothing else.
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "hasura-names.py")


class HasuraNames(unittest.TestCase):
    def convert(self, flag, metadata):
        """The document made of this metadata, and the lines of standard error."""
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "metadata.json")
            with open(path, "w") as fh:
                json.dump(metadata, fh)
            done = subprocess.run([sys.executable, SCRIPT, flag, path],
                                  capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout), done.stderr.splitlines()

    def functions(self, configuration, definition):
        """What is written of the functions, where `f` is tracked with this
        configuration and `c` is a computed field of this definition."""
        document, notes = self.convert("--file", {"version": 3, "sources": [{
            "name": "default",
            "tables": [{"table": {"schema": "public", "name": "t"},
                        "computed_fields": [{"name": "c", "definition": definition}]}],
            "functions": [{"function": {"schema": "public", "name": "f"},
                           "configuration": configuration}],
        }]})
        return document.get("functions", {}), notes

    def test_a_session_argument_is_named_unless_the_server_knows_it(self):
        for argument, expected in (
            ("hasura_session", {}),
            ("claims", {"public.f": {"session_argument": "claims"},
                        "app.c": {"session_argument": "claims"}}),
        ):
            functions, _ = self.functions(
                {"session_argument": argument},
                {"function": {"schema": "app", "name": "c"}, "session_argument": argument})
            self.assertEqual(functions, expected)

    def test_two_names_for_one_functions_session_are_said(self):
        functions, notes = self.functions(
            {"exposed_as": "query", "session_argument": "caller"},
            {"function": "f", "session_argument": "claims"})
        self.assertEqual(functions, {
            "public.f": {"exposed_as": "query", "session_argument": "caller"}})
        self.assertTrue(any(note.startswith(
            'note: public.t computed_fields[c] names "claims" as the session argument of public.f')
            for note in notes), notes)

    def test_a_function_tracked_again_has_the_last_session_argument(self):
        def track(configuration):
            return {"type": "pg_track_function",
                    "args": {"function": "f", "configuration": configuration}}

        for last, expected in (("caller", {"public.f": {"session_argument": "caller"}}),
                               ("hasura_session", {})):
            document, _ = self.convert("--commands", [
                track({"session_argument": "claims"}), track({"session_argument": last})])
            self.assertEqual(document.get("functions", {}), expected)

    def test_backend_only_is_kept_on_every_write(self):
        granted = {"role": "user", "permission": {"filter": {}, "backend_only": True}}
        document, notes = self.convert("--file", {"version": 3, "sources": [{
            "name": "default",
            "tables": [{"table": {"schema": "public", "name": "t"},
                        "update_permissions": [granted],
                        "delete_permissions": [granted]}],
        }]})
        user = document["public.t"]["permissions"]["user"]
        self.assertIs(user["update"]["backend_only"], True)
        self.assertIs(user["delete"]["backend_only"], True)
        self.assertFalse([note for note in notes if "does not read" in note], notes)


if __name__ == "__main__":
    unittest.main()
