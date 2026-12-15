#!/usr/bin/env python3
"""Checks a Codex CLI's app-server protocol against what Orkivo uses (docs/provider-engine.md §11).

Runs `<codex> app-server generate-json-schema --experimental`, finds the methods Orkivo's Codex
code names (string literals in crates/orkivo-core/src/engine/codex.rs and usage.rs that are
methods of the schema or of the saved one), and compares them with
crates/orkivo-core/tests/fixtures/engine/codex/schema-<version>.json:

  - a method Orkivo uses that this CLI does not have fails the check;
  - a parameter field the saved schema has and this CLI lost is reported.

    python3 scripts/codex_schema_check.py [--codex PATH] [--update]

`--update` saves this CLI's methods and fields as schema-<its version>.json. No model is called.
"""
import argparse
import glob
import json
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FIXTURES = os.path.join(ROOT, "crates/orkivo-core/tests/fixtures/engine/codex")
SOURCES = ["crates/orkivo-core/src/engine/codex.rs", "crates/orkivo-core/src/usage.rs"]
KINDS = {"ClientRequest.json": "request", "ServerRequest.json": "serverRequest",
         "ServerNotification.json": "notification", "ClientNotification.json": "clientNotification"}


def version(codex):
    out = subprocess.run([codex, "--version"], capture_output=True, text=True, check=True).stdout
    found = re.search(r"\d+\.\d+\.\d+", out)
    if not found:
        sys.exit(f"cannot read the version in {out!r}")
    return found.group(0)


def params_of(entry, definitions):
    """The property names of a method's params, following one `$ref`."""
    params = entry.get("properties", {}).get("params", {})
    ref = params.get("$ref", "")
    if ref.startswith("#/definitions/"):
        params = definitions.get(ref.split("/")[-1], {})
    return sorted(params.get("properties", {}))


def methods(codex):
    with tempfile.TemporaryDirectory() as out:
        subprocess.run([codex, "app-server", "generate-json-schema", "--experimental", "--out", out],
                       check=True, capture_output=True)
        found = {}
        for name, kind in KINDS.items():
            path = os.path.join(out, name)
            if not os.path.exists(path):
                continue
            schema = json.load(open(path))
            definitions = schema.get("definitions", {})
            for entry in schema.get("oneOf", []):
                enum = entry.get("properties", {}).get("method", {}).get("enum", [])
                for method in enum:
                    found[method] = {"kind": kind, "params": params_of(entry, definitions)}
        return found


def literals():
    words = set()
    for source in SOURCES:
        words |= set(re.findall(r'"([A-Za-z]+(?:/[A-Za-z]+)+|initialize|initialized|execCommandApproval|applyPatchApproval|error)"',
                                open(os.path.join(ROOT, source)).read()))
    return words


def saved():
    paths = glob.glob(os.path.join(FIXTURES, "schema-*.json"))
    key = lambda p: tuple(int(x) for x in re.findall(r"\d+", os.path.basename(p))[:3])
    return json.load(open(max(paths, key=key))) if paths else None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--codex", default="codex")
    parser.add_argument("--update", action="store_true")
    args = parser.parse_args()
    v = version(args.codex)
    now = methods(args.codex)
    before = saved()
    known = set(now) | set((before or {}).get("methods", {}))
    used = sorted(literals() & known)
    if args.update:
        path = os.path.join(FIXTURES, f"schema-{v}.json")
        data = {"codex": v, "methods": {m: now[m] for m in used if m in now}}
        with open(path, "w") as f:
            json.dump(data, f, indent=1, sort_keys=True)
            f.write("\n")
        print(f"saved {len(data['methods'])} methods to {os.path.relpath(path, ROOT)}")
        return 0
    missing = [m for m in used if m not in now]
    for m in missing:
        print(f"MISSING  {m}: Orkivo uses it, codex-cli {v} does not have it")
    if before:
        for m, old in sorted(before["methods"].items()):
            lost = sorted(set(old["params"]) - set(now.get(m, {}).get("params", [])))
            if m in now and lost:
                print(f"CHANGED  {m}: params no longer have {', '.join(lost)} (saved: codex-cli {before['codex']})")
        for m in used:
            if m not in before["methods"]:
                print(f"NEW      {m}: used now, not in the saved schema; run with --update")
    print(f"codex-cli {v}: {len(used) - len(missing)} of {len(used)} methods Orkivo uses are there")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
