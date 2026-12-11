"""Check that the workspace declares every dependency's version and default features.

Every `[workspace.dependencies]` entry of the root `Cargo.toml` is a table with
`default-features = false` and without `features`. Every dependency of a member manifest, in
`dependencies`, `dev-dependencies` and `build-dependencies`, also under `target.<cfg>`, is a table
with `workspace = true` and no keys besides `workspace`, `features` and `optional`. The members are
the ones `cargo metadata` reports, so globs and path dependencies Cargo includes count too.

Usage: check_manifests.py [<workspace root>], the current directory by default. Prints every
violation and exits with 1 if there is any. If `cargo metadata` fails, exits with its status.
"""

import json
import os
import subprocess
import sys
import tomllib

DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
MEMBER_KEYS = {"workspace", "features", "optional"}


def main():
    root = sys.argv[1] if len(sys.argv) > 1 else "."
    try:
        violations = workspace_violations(root)
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
    for violation in violations:
        print(violation)
    sys.exit(1 if violations else 0)


def workspace_violations(root):
    root = os.path.realpath(root)
    manifest = os.path.join(root, "Cargo.toml")
    dependencies = load(manifest)["workspace"].get("dependencies", {})
    violations = root_violations(relative(root, manifest), dependencies)
    for member_manifest in member_manifests(manifest):
        violations += member_violations(relative(root, member_manifest), load(member_manifest))
    return violations


def member_manifests(manifest):
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--manifest-path", manifest],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    return sorted(package["manifest_path"] for package in json.loads(metadata.stdout)["packages"])


def relative(root, path):
    return os.path.relpath(path, root)


def load(manifest):
    with open(manifest, "rb") as file:
        return tomllib.load(file)


def root_violations(manifest, dependencies):
    violations = []
    for name, spec in dependencies.items():
        location = f"{manifest}: workspace.dependencies.{name}"
        if not isinstance(spec, dict):
            violations.append(f"{location}: not a table with default-features = false")
            continue
        if spec.get("default-features") is not False:
            violations.append(f"{location}: lacks default-features = false")
        if "features" in spec:
            violations.append(f"{location}: declares features, which belong to the crate")
    return violations


def member_violations(manifest, document):
    tables = [(table, document.get(table, {})) for table in DEPENDENCY_TABLES]
    for cfg, target in document.get("target", {}).items():
        tables += [(f"target.{cfg}.{table}", target.get(table, {})) for table in DEPENDENCY_TABLES]
    violations = []
    for table, dependencies in tables:
        for name, spec in dependencies.items():
            location = f"{manifest}: {table}.{name}"
            if not isinstance(spec, dict) or spec.get("workspace") is not True:
                violations.append(f"{location}: lacks workspace = true")
                continue
            for key in sorted(spec.keys() - MEMBER_KEYS):
                violations.append(f"{location}: declares {key}, only features and optional are allowed")
    return violations


if __name__ == "__main__":
    main()
