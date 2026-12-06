#!/usr/bin/env python3
"""Fail when a bundled crate declares no licence or one we cannot ship.

Blocker ships a single binary, so every crate in the resolved dependency graph
ends up in the distributed artefact. `cargo metadata` reports the licence each
crate declares; this gate requires all of them to be on the allow-list.

Run locally from the repository root:

    python3 .github/scripts/check-licenses.py
    python3 .github/scripts/check-licenses.py --manifest-path desktop/src-tauri/Cargo.toml
"""

import argparse
import json
import re
import subprocess
import sys

# Licences that permit redistribution of a compiled binary, with or without a
# notice obligation that the packaged LICENSE file already covers.
ALLOWED = {
    "0BSD",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "CC0-1.0",
    "ISC",
    "MIT",
    "MPL-2.0",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
}


def declared_licenses(expression):
    """Split an SPDX expression into the identifiers it is built from."""
    if not expression:
        return []
    # Drop the operators and grouping; keep the identifiers themselves.
    # Both `/` and `OR` are disjunctions in SPDX.
    tokens = re.split(r"\s*(?:/|OR|AND|WITH)\s*|[()]", expression)
    return [token for token in (part.strip() for part in tokens) if token]


def check(manifest_path):
    command = ["cargo", "metadata", "--locked", "--format-version", "1"]
    if manifest_path:
        command += ["--manifest-path", manifest_path]
    output = subprocess.run(command, capture_output=True, text=True)
    if output.returncode != 0:
        print(output.stderr.strip(), file=sys.stderr)
        return 1

    metadata = json.loads(output.stdout)
    resolved = {node["id"] for node in metadata.get("resolve", {}).get("nodes", [])}
    problems = []
    checked = 0

    for package in metadata["packages"]:
        if resolved and package["id"] not in resolved:
            continue
        # The workspace crates are ours and carry the repository licence.
        if package.get("source") is None:
            continue
        checked += 1
        expression = package.get("license")
        identifiers = declared_licenses(expression)
        if not identifiers:
            problems.append(f"{package['name']} {package['version']}: no licence declared")
            continue
        # Dual licences (OR): the crate is usable if ANY option is allowed.
        if any(token in ALLOWED for token in identifiers):
            continue
        # No allowed option in the expression.
        problems.append(
            f"{package['name']} {package['version']}: "
            f"{expression} (no allowed option in {', '.join(identifiers)})"
        )

    where = manifest_path or "Cargo.toml"
    if problems:
        print(f"Disallowed dependency licences for {where}:", file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1

    print(f"{where}: {checked} dependency crates declare an allowed licence")
    return 0


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--manifest-path")
    arguments = parser.parse_args()
    return check(arguments.manifest_path)


if __name__ == "__main__":
    sys.exit(main())
