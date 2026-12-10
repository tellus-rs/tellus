import os
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from check_manifests import workspace_violations

CHECKER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check_manifests.py")

ROOT = """\
[workspace]
resolver = "3"
members  = [ "member", "tellus" ]

[workspace.dependencies]
serde  = { version = "1.0", default-features = false }
tellus = { path = "tellus", version = "0.1.0", default-features = false }
"""

MEMBER = """\
[package]
name    = "member"
version = "0.1.0"
edition = "2024"

[dependencies]
serde = { workspace = true, features = [ "std" ], optional = true }

[dev-dependencies]
tellus = { workspace = true }

[target.'cfg(unix)'.build-dependencies]
serde = { workspace = true }
"""

SHORTHAND = """\
[package]
name    = "{name}"
version = "0.1.0"
edition = "2024"

[dependencies]
serde = "1"
"""


class WorkspaceViolations(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.TemporaryDirectory()
        self.write_root(ROOT)
        self.write_member(MEMBER)
        self.write_package("tellus", SHORTHAND.format(name="tellus").replace('serde = "1"', ""))

    def tearDown(self):
        self.root.cleanup()

    def write_root(self, content):
        self.write("Cargo.toml", content)

    def write_member(self, content):
        self.write_package("member", content)

    def write_package(self, directory, content):
        self.write(os.path.join(directory, "Cargo.toml"), content)
        self.write(os.path.join(directory, "src", "lib.rs"), "")

    def write(self, path, content):
        path = os.path.join(self.root.name, path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as file:
            file.write(content)

    def violations(self):
        return workspace_violations(self.root.name)

    def run_checker(self):
        return subprocess.run(
            [sys.executable, "-I", CHECKER, self.root.name], capture_output=True, text=True
        )

    def test_a_conforming_workspace_has_no_violations(self):
        self.assertEqual(self.violations(), [])

    def test_a_root_entry_without_default_features_false(self):
        self.write_root(ROOT.replace('"1.0", default-features = false', '"1.0"'))
        self.assertEqual(
            self.violations(),
            ["Cargo.toml: workspace.dependencies.serde: lacks default-features = false"],
        )

    def test_a_root_entry_with_default_features_true(self):
        self.write_root(ROOT.replace('"1.0", default-features = false', '"1.0", default-features = true'))
        self.assertEqual(
            self.violations(),
            ["Cargo.toml: workspace.dependencies.serde: lacks default-features = false"],
        )

    def test_a_root_entry_with_features(self):
        self.write_root(ROOT.replace("default-features = false }", 'default-features = false, features = [ "std" ] }', 1))
        self.assertEqual(
            self.violations(),
            ["Cargo.toml: workspace.dependencies.serde: declares features, which belong to the crate"],
        )

    def test_a_root_shorthand(self):
        self.write_root(ROOT.replace('{ version = "1.0", default-features = false }', '"1.0"'))
        self.assertEqual(
            self.violations(),
            ["Cargo.toml: workspace.dependencies.serde: not a table with default-features = false"],
        )

    def test_a_member_entry_with_a_version(self):
        self.write_member(MEMBER.replace('serde = { workspace = true, features', 'serde = { version = "1.0", features'))
        self.assertEqual(
            self.violations(),
            ["member/Cargo.toml: dependencies.serde: lacks workspace = true"],
        )

    def test_a_member_shorthand(self):
        self.write_member(MEMBER.replace('tellus = { workspace = true }', 'tellus = "0.6"'))
        self.assertEqual(
            self.violations(),
            ["member/Cargo.toml: dev-dependencies.tellus: lacks workspace = true"],
        )

    def test_a_member_path_dependency(self):
        self.write_member(MEMBER.replace('tellus = { workspace = true }', 'tellus = { path = "../tellus" }'))
        self.assertEqual(
            self.violations(),
            ["member/Cargo.toml: dev-dependencies.tellus: lacks workspace = true"],
        )

    def test_a_member_entry_with_default_features(self):
        self.write_member(MEMBER.replace('tellus = { workspace = true }', 'tellus = { workspace = true, default-features = false }'))
        self.assertEqual(
            self.violations(),
            [
                "member/Cargo.toml: dev-dependencies.tellus: declares default-features,"
                " only features and optional are allowed"
            ],
        )

    def test_a_member_entry_with_another_key(self):
        self.write_member(MEMBER.replace('tellus = { workspace = true }', 'tellus = { workspace = true, package = "tellus" }'))
        self.assertEqual(
            self.violations(),
            ["member/Cargo.toml: dev-dependencies.tellus: declares package, only features and optional are allowed"],
        )

    def test_a_member_target_entry(self):
        self.write_member(MEMBER.replace("serde = { workspace = true }\n", 'serde = { version = "1.0" }\n'))
        self.assertEqual(
            self.violations(),
            ["member/Cargo.toml: target.cfg(unix).build-dependencies.serde: lacks workspace = true"],
        )

    def test_a_glob_member(self):
        self.write_root(ROOT.replace('[ "member", "tellus" ]', '[ "member", "tellus", "crates/*" ]'))
        self.write_package(os.path.join("crates", "globbed"), SHORTHAND.format(name="globbed"))
        self.assertEqual(
            self.violations(),
            ["crates/globbed/Cargo.toml: dependencies.serde: lacks workspace = true"],
        )

    def test_a_member_cargo_includes_as_a_path_dependency(self):
        self.write_root(ROOT + 'nested = { path = "nested", default-features = false }\n')
        self.write_member(MEMBER.replace("[dev-dependencies]\n", "[dev-dependencies]\nnested = { workspace = true }\n"))
        self.write_package("nested", SHORTHAND.format(name="nested"))
        self.assertEqual(
            self.violations(),
            ["nested/Cargo.toml: dependencies.serde: lacks workspace = true"],
        )

    def test_the_checker_passes_silently_on_a_conforming_workspace(self):
        result = self.run_checker()
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "", ""))

    def test_the_checker_prints_every_violation_and_fails(self):
        self.write_root(ROOT.replace('"1.0", default-features = false', '"1.0"'))
        self.write_member(MEMBER.replace('tellus = { workspace = true }', 'tellus = "0.6"'))
        result = self.run_checker()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "Cargo.toml: workspace.dependencies.serde: lacks default-features = false",
                "member/Cargo.toml: dev-dependencies.tellus: lacks workspace = true",
            ],
        )

    def test_the_checker_exits_with_cargos_status_if_cargo_fails(self):
        self.write_root(ROOT.replace('[ "member", "tellus" ]', '[ "member", "tellus", "missing" ]'))
        result = self.run_checker()
        self.assertEqual(result.returncode, 101)
        self.assertEqual(result.stdout, "")
        self.assertIn("missing", result.stderr)
        self.assertNotIn("Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
