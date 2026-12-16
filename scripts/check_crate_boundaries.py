#!/usr/bin/env python3
"""Enforce dependency direction without capping Mercury's workspace crates."""
from __future__ import annotations

import argparse
from collections import deque
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
FOUNDATIONS = {"engine", "library", "native-speech", "support"}
INTEGRATIONS = {"desktop", "gateway", "plugins", "providers", "python-host", "telegram"}
PYTHON_FFI = {"pyo3", "pyo3-build-config"}


def read_metadata(repo: Path) -> dict:
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
        cwd=repo, check=True, capture_output=True, text=True, encoding="utf-8",
    )
    return json.loads(result.stdout)


def paths_from(source: str, edges: dict[str, set[str]]):
    """Yield one shortest witness for each package reachable from source."""
    visited = {source}
    pending = deque([(source,)])
    while pending:
        path = pending.popleft()
        for target in sorted(edges[path[-1]] - visited):
            visited.add(target)
            extended = (*path, target)
            pending.append(extended)
            yield extended


def check(metadata: dict) -> tuple[int, int, list[str]]:
    root = Path(metadata["workspace_root"]).resolve()
    members = set(metadata["workspace_members"])
    packages = {pkg["name"]: pkg for pkg in metadata["packages"] if pkg["id"] in members}
    directories = {name: Path(pkg["manifest_path"]).resolve().parent for name, pkg in packages.items()}
    names_by_path = {directory: name for name, directory in directories.items()}
    roles = {name: directory.relative_to(root).parts for name, directory in directories.items()}
    edges: dict[str, set[str]] = {name: set() for name in packages}
    findings = set()
    for name, package in packages.items():
        for dependency in package["dependencies"]:
            target_name = dependency["name"]
            if target_name in PYTHON_FFI and name != "mercury-python-host":
                findings.add(f"{name}: only mercury-python-host can declare {target_name}")
            if dependency["kind"] == "dev":
                continue
            local_path = dependency.get("path")
            target = names_by_path.get(Path(local_path).resolve()) if local_path else None
            if target_name in packages and target_name != target:
                findings.add(f"{name}: {target_name} must resolve to its workspace manifest")
            if target:
                edges[name].add(target)

    foundation = {name for name, parts in roles.items() if len(parts) >= 2 and parts[0] == "crates" and parts[1] in FOUNDATIONS}
    integration = {name for name, parts in roles.items() if len(parts) >= 2 and parts[0] == "crates" and parts[1] in INTEGRATIONS}
    stock = {name: parts[2] for name, parts in roles.items()
             if len(parts) >= 3 and parts[:2] == ("crates", "plugins") and parts[2] != "reliquary"}
    gateway_core = {name for name, parts in roles.items() if parts[:3] == ("crates", "gateway", "core")}
    assembly = {name for name, parts in roles.items() if parts == ("crates", "gateway") or parts[:2] == ("crates", "desktop")
                or parts[:3] == ("crates", "providers", "cliproxyapi-launcher")}
    providers = {name for name, parts in roles.items() if parts[:2] == ("crates", "providers")} - assembly
    for source in sorted(foundation):
        for path in paths_from(source, edges):
            if path[-1] in integration:
                findings.add("Foundation reaches an integration: " + " -> ".join(path))
    for source in sorted(stock.keys() | gateway_core):
        for path in paths_from(source, edges):
            destination = path[-1]
            other_adapter = destination in stock and stock[destination] != stock.get(source)
            if other_adapter or destination in assembly:
                findings.add("Gateway core or adapter reaches a stock adapter or assembly: " + " -> ".join(path))
            elif destination in providers:
                findings.add("Gateway core or adapter reaches a concrete provider: " + " -> ".join(path))
    # A concrete provider is a library the assemblies load: it builds on the foundations only.
    for source in sorted(providers):
        for path in paths_from(source, edges):
            if path[-1] in integration and roles[path[-1]][:3] != roles[source][:3]:
                findings.add("Concrete provider reaches an integration or assembly: " + " -> ".join(path))
    return len(packages), sum(map(len, edges.values())), sorted(findings)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    args = parser.parse_args()
    try:
        packages, edges, findings = check(read_metadata(args.repo.resolve()))
    except subprocess.CalledProcessError as error:
        print(error.stderr or str(error), file=sys.stderr)
        return 1
    if findings:
        for finding in findings:
            print(finding, file=sys.stderr)
        return 1
    print(f"Crate boundaries passed for {packages} crates and {edges} production or build edges")
    return 0


if __name__ == "__main__":
    sys.exit(main())
