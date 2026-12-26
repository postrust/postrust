#!/usr/bin/env python3
"""
Tests of scripts/hasura-names.py on inherited roles, the allowlist and
functions.

    python scripts/test_hasura_names.py

Needs PyYAML and nothing else. The inputs are the Rust converter's fixtures,
in crates/postrust-hasura-metadata/tests/fixtures, and `expected/` holds the
document both converters give for them. What the script prints for the other
fixtures is compared by that crate's tests/agreement.rs.
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "hasura-names.py")
FIXTURES = os.path.join(HERE, "..", "crates", "postrust-hasura-metadata", "tests", "fixtures")


def run(flag, *paths):
    """The exit status, what was printed, and the lines of standard error."""
    done = subprocess.run([sys.executable, SCRIPT, flag, *paths],
                          capture_output=True, text=True)
    return done.returncode, done.stdout, done.stderr.splitlines()


def fixture(path):
    return os.path.join(FIXTURES, *path.split("/"))


class HasuraNames(unittest.TestCase):
    maxDiff = None

    def converted(self, flag, *paths):
        status, printed, notes = run(flag, *paths)
        self.assertEqual(status, 0, notes)
        return json.loads(printed), notes

    def convert(self, metadata):
        """Convert metadata written here, as an export."""
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "metadata.json")
            with open(path, "w") as fh:
                json.dump(metadata, fh)
            return run("--file", path)

    def assert_expected(self, name, flag, path):
        document, notes = self.converted(flag, fixture(path))
        with open(fixture(f"expected/{name}.json")) as fh:
            self.assertEqual(document, json.load(fh))
        return notes

    def assert_notes(self, notes, starts):
        """These notes and no others, but for the summary."""
        said = [note for note in notes if "need a name written down" not in note
                and "function(s) are written down" not in note]
        self.assertEqual(len(said), len(starts), said)
        for note, start in zip(said, starts):
            self.assertTrue(note.startswith(f"note: {start}"), note)

    def test_inherited_roles(self):
        notes = self.assert_expected("inherited_roles", "--file", "export/inherited_roles.yaml")
        self.assert_notes(notes, [
            'inherited role "nobody": nothing in this metadata grants its parent ghost',
            'public.employee.select for "lead" leaves remarks, salary out of every row',
            'public.employee.select for "lead_auditor" leaves name, remarks out of every row',
            'public.employee.delete for "lead" is not inherited',
            'public.employee.delete for "lead_auditor" is not inherited',
        ])

    def test_allowlist(self):
        notes = self.assert_expected("allowlist", "--file", "export/allowlist.yaml")
        self.assert_notes(notes, [
            "allowlist[app]: a query has no text",
            "allowlist[gone]: no query collection has this name",
        ])

    def test_both_in_a_metadata_directory(self):
        notes = self.assert_expected(
            "allowlist_directory", "--metadata-dir", "allowlist_directory")
        # `caller` is a role only actions.yaml mentions, so it is not missing.
        self.assert_notes(notes, [])

    def test_commands_add_and_drop_inherited_roles(self):
        document, _ = self.converted("--commands", fixture("inherited/corpus/functions.yaml"))
        self.assertEqual(document["functions"]["public.add_to_score"]["roles"],
                         ["role1", "role2", "inherited_role1"])

        granted = {"type": "pg_create_delete_permission",
                   "args": {"table": "t", "role": "a", "permission": {"filter": {}}}}
        add = {"type": "add_inherited_role", "args": {"role_name": "heir", "role_set": ["a"]}}
        drop = {"type": "drop_inherited_role", "args": {"role_name": "heir"}}
        for commands, inherits in (([granted, add], True), ([granted, add, add], True),
                                   ([granted, add, drop], False)):
            with tempfile.TemporaryDirectory() as directory:
                path = os.path.join(directory, "commands.yaml")
                with open(path, "w") as fh:
                    json.dump(commands, fh)
                document, _ = self.converted("--commands", path)
            self.assertEqual("heir" in document["public.t"]["permissions"], inherits)

    def test_an_allowlist_is_written_where_no_table_is_tracked(self):
        status, printed, _ = self.convert({
            "version": 3, "sources": [],
            "query_collections": [
                {"name": "c", "definition": {"queries": [{"name": "q", "query": "{ x }"}]}}],
            "allowlist": [{"collection": "c"}],
        })
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(printed),
                         {"tables": {}, "allowlist": [{"name": "c/q", "query": "{ x }"}]})

    def test_inherited_roles_that_cannot_be_read_are_refused(self):
        def role(name, *parents):
            return {"role_name": name, "role_set": list(parents)}

        for inherited, error in (
            ([role("a", "b"), role("b", "c"), role("c", "b")],
             "error: inherited roles form a cycle: b -> c -> b"),
            ([role("a", "a")], "error: inherited roles form a cycle: a -> a"),
            ([role("a"), role("a")], 'error: the inherited role "a" is defined twice'),
            ([{"role_name": "a"}], 'error: "inherited_roles" is not a list'),
            (role("a"), 'error: "inherited_roles" is not a list'),
        ):
            status, printed, notes = self.convert(
                {"version": 3, "sources": [], "inherited_roles": inherited})
            self.assertEqual((status, printed), (1, ""), inherited)
            self.assertTrue(notes[-1].startswith(error), notes)

    def test_what_is_not_metadata_is_refused(self):
        for metadata in ([], {"error": "no"}, {"version": 9, "sources": []}, "text"):
            status, printed, notes = self.convert(metadata)
            self.assertEqual((status, printed), (1, ""), metadata)
            self.assertTrue(notes[0].startswith("error: not Hasura metadata"), notes)
        status, printed, _ = self.convert({"version": 3, "sources": []})
        self.assertEqual((status, json.loads(printed)), (0, {}))

    def test_allowlist_from_commands(self):
        notes = self.assert_expected(
            "allowlist_commands", "--commands", "commands/3_allowlist.yaml")
        self.assert_notes(notes, [
            "add_query_to_collection: the collection it names was not created",
            "no table grants any role anything",
        ])

    def test_the_forms_a_command_comes_in(self):
        notes = self.assert_expected("forms", "--commands", "commands/4_forms.yaml")
        self.assert_notes(notes, ["public.memo untrack_table: this command is not applied"])

    def computed_field_and_function(self, definition, configuration):
        status, printed, notes = self.convert({"version": 3, "sources": [{
            "tables": [{
                "table": "t",
                "computed_fields": [{"name": "c", "definition": definition}],
                "select_permissions": [
                    {"role": "u", "permission": {"columns": "*", "filter": {}}}],
            }],
            "functions": [{"function": "f", "configuration": configuration}],
        }]})
        self.assertEqual(status, 0, notes)
        return json.loads(printed)["functions"], notes

    def test_a_session_argument_is_named_unless_the_server_knows_it(self):
        for argument, expected in (
            ("hasura_session", {"public.f": {}}),
            ("claims", {"public.f": {"session_argument": "claims"},
                        "app.c": {"session_argument": "claims"}}),
        ):
            functions, notes = self.computed_field_and_function(
                {"function": {"schema": "app", "name": "c"}, "session_argument": argument},
                {"session_argument": argument})
            self.assertEqual(functions, expected)
            self.assert_notes(notes, [])

    def test_a_computed_fields_session_argument_joins_what_is_said_of_its_function(self):
        definition = {"function": "f", "session_argument": "claims"}
        functions, notes = self.computed_field_and_function(
            definition, {"exposed_as": "query", "session_argument": "hasura_session"})
        self.assertEqual(functions,
                         {"public.f": {"exposed_as": "query", "session_argument": "claims"}})
        self.assert_notes(notes, [])

        functions, notes = self.computed_field_and_function(
            definition, {"session_argument": "caller"})
        self.assertEqual(functions, {"public.f": {"session_argument": "caller"}})
        self.assert_notes(notes, [
            'public.t computed_fields[c] names "claims" as the session argument of public.f'])

    def test_a_function_tracked_again_has_the_last_session_argument(self):
        def track(configuration):
            return {"type": "pg_track_function",
                    "args": {"function": "f", "configuration": configuration}}

        for last, expected in (("caller", {"session_argument": "caller"}),
                               ("hasura_session", {})):
            with tempfile.TemporaryDirectory() as directory:
                path = os.path.join(directory, "commands.yaml")
                with open(path, "w") as fh:
                    json.dump([track({"session_argument": "claims"}),
                               track({"session_argument": last})], fh)
                document, notes = self.converted("--commands", path)
            self.assertEqual(document["functions"], {"public.f": expected})
            self.assert_notes(notes, [])

    def test_an_export_that_withholds_introspection(self):
        self.assert_expected("introspection", "--file", "export/introspection.json")


if __name__ == "__main__":
    unittest.main()
