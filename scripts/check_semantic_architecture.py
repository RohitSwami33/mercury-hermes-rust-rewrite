#!/usr/bin/env python3
"""Refresh the Rust graph and enforce Mercury's Pitlord policy."""
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
POLICY = Path("tools/pitlord/policy.json")
RATCHET = POLICY.with_name("complexity-ratchet.json")


def executable(flag: str | None, name: str) -> str:
    if flag is not None:
        return str(Path(flag).resolve(strict=True))
    found = shutil.which(name)
    if not found:
        raise RuntimeError(f"Missing {name}. Pass --{name} or put the pinned executable on PATH.")
    return found


def run(command: list[str], repo: Path, deadline: float, *, env: dict[str, str] | None = None) -> str:
    timeout = min(240, deadline - time.monotonic())
    if timeout <= 0:
        raise RuntimeError("Semantic architecture check reached its overall timeout")
    print("+ " + subprocess.list2cmdline(command), flush=True)
    group = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt" else {"start_new_session": True}
    with subprocess.Popen(command, cwd=repo, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, encoding="utf-8", errors="replace", **group) as process:
        try:
            output, errors = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired as error:
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
            else:
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            raise RuntimeError(f"{Path(command[0]).name} timed out after {timeout:.0f}s") from error
    if errors:
        print(errors, file=sys.stderr, end="")
    if process.returncode != 0:
        print(output, end="")
        raise RuntimeError(f"{Path(command[0]).name} exited with {process.returncode}")
    return output


def require_evidence(analysis: dict, policy: Path) -> None:
    if analysis.get("schema") != "pitlord.area-analysis.v1":
        raise RuntimeError("Unknown Pitlord area-analysis schema")
    required = {area["id"] for area in json.loads(policy.read_text(encoding="utf-8"))["areas"]} - {"support"}
    seen = {area["id"] for area in analysis["areas"] if area["kind_counts"].get("file", 0)}
    ownership = analysis["ownership"]
    summary = analysis["summary"]
    if (required - seen or not ownership["checked_nodes"] or ownership["unowned_nodes"]
            or ownership["overlapping_nodes"] or not summary["relationships_selected"]
            or not summary["dependency_count"]):
        raise RuntimeError(f"Incomplete graph evidence. Missing populated areas: {sorted(required - seen)}. Ownership: {ownership}")
    print(f"Verified {ownership['checked_nodes']} graph-owned files across {len(seen)} areas")


def naming_exceptions(entries: list, tracked: set[str], pattern: re.Pattern) -> dict:
    allowed = {}
    for entry in entries:
        path, literal, count = entry["path"], entry["literal"], entry["count"]
        if (path not in tracked or path.lower().endswith(".md") or not pattern.search(literal)
                or "\n" in literal or "\r" in literal or type(count) is not int or count < 1
                or not entry["reason"].strip() or not entry["remove_when"].strip()
                or literal in allowed.get(path, {})):
            raise ValueError(f"Invalid naming exception: {entry}")
        allowed.setdefault(path, {})[literal] = count
    return allowed


def mask_literals(path: str, content: str, allowed: dict) -> str:
    if not allowed:
        return content
    found = Counter()

    def mask(match):
        found[match[0]] += 1
        return " " * len(match[0])

    literals = []
    for literal in sorted(allowed, key=len, reverse=True):
        start = r"(?<!\w)" if re.match(r"\w", literal) else ""
        end = r"(?!\w)" if re.search(r"\w$", literal) else ""
        literals.append(start + re.escape(literal) + end)
    masked = re.sub("|".join(literals), mask, content)
    if found != allowed:
        raise ValueError(f"{path}: expected {allowed}, found {dict(found)}")
    return masked


def check_naming(repo: Path, pitlord: str, deadline: float) -> None:
    policy = repo / POLICY.with_name("naming.json")
    registry = policy.with_name("naming-exceptions.json")
    pattern = re.compile(json.loads(policy.read_text("utf-8"))["rules"][0]["regex"])
    paths = subprocess.check_output(["git", "ls-files", "-z"], cwd=repo)
    tracked = set(paths.decode().split("\0")) - {""}
    allowed = naming_exceptions(json.loads(registry.read_text("utf-8")), tracked, pattern)
    with tempfile.TemporaryDirectory() as directory:
        current = Path(directory)
        violations = []
        for path in sorted(tracked):
            source = repo / path
            if pattern.search(path):
                violations.append(path)
            if source.is_symlink():
                raise ValueError(f"Unexpected tracked symlink: {path}")
            data = source.read_bytes()
            content = data.decode("utf-8", "replace") if b"\0" not in data[:8000] else ""
            masked = mask_literals(path, content, allowed.get(path))
            target = current / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(masked.encode())
            if path.lower().endswith(".md") or source in (policy, registry) or not pattern.search(masked):
                continue
            # Some file types and long lines are skipped by the pinned scanner.
            violations.extend(f"{path}:{number}" for number, line in enumerate(masked.splitlines(), 1)
                              if pattern.search(line))
        print(run([pitlord, "check", "--policy", str(policy), "--repo", str(current)], repo, deadline), end="")
        if violations:
            raise ValueError("Unapproved legacy names:\n" + "\n".join(violations))


def build_snapshot(repo: Path, lexicon: str, arcana: str, adapters: Path, deadline: float) -> Path:
    lexicon_state = repo / ".warlock/lexicon"
    arcana_state = repo / ".warlock/arcana"
    if (lexicon_state / "config.json").is_file():
        scan = [lexicon, "scan", "--repo", str(repo)]
    else:
        scan = [lexicon, "init", "--repo", str(repo), "--languages", "rust",
                "--adapters", str(adapters)]
    # Pin the input too, even in checkouts with pre-0.5 state or a user override.
    print(run(scan, repo, deadline, env={**os.environ, "LEXICON_STATE_DIR": str(lexicon_state)}), end="")
    print(run([arcana, "sync", "--lexicon", str(lexicon_state), "--state", str(arcana_state)], repo, deadline), end="")
    snapshot_id = (lexicon_state / "CURRENT").read_text(encoding="utf-8").strip()
    if (arcana_state / "CURRENT").read_text(encoding="utf-8").strip() != snapshot_id:
        raise RuntimeError("Arcana did not consume the current Lexicon snapshot")
    digest = snapshot_id.removeprefix("sha256:")
    if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
        raise RuntimeError("Invalid Lexicon snapshot identity")
    return arcana_state / "snapshots" / digest


def check_ceilings(repo: Path, base: Path) -> None:
    # Only the initial adoption has no ratchet on the base branch.
    if not (base / RATCHET).is_file():
        return
    previous = json.loads((base / RATCHET).read_text(encoding="utf-8"))["entries"]
    current = json.loads((repo / RATCHET).read_text(encoding="utf-8"))["entries"]
    raised = [key for key, value in current.items() if key not in previous or value > previous[key]]
    if raised:
        raise ValueError("New or increased complexity ceilings: " + ", ".join(sorted(raised)))


def check_scan_regressions(pitlord: str, base: Path, before: Path, repo: Path, after: Path, deadline: float) -> None:
    with tempfile.TemporaryDirectory() as directory:
        scan = [pitlord, "scan", "--path-prefix", "crates", "--ratchet", str(Path(directory) / "scan.json"),
                "--analyzers", "boundary-bypass,dependency-depth,hub-bottleneck,dependency-pressure,dependency-knots"]
        run([*scan, "--repo", str(base), "--snapshot", str(before), "--ratchet-seed"], base, deadline)
        print(run([*scan, "--repo", str(repo), "--snapshot", str(after)], repo, deadline), end="")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    for name in ("lexicon", "arcana", "pitlord"):
        parser.add_argument(f"--{name}", help=f"pinned {name} executable")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--adapters", type=Path, help="adapter directory from the pinned Lexicon source")
    mode.add_argument("--naming-only", action="store_true", help="check tracked names without loading the Rust graph")
    parser.add_argument("--base-repo", type=Path, help="separate checkout for layer and scan regression checks")
    parser.add_argument("--tighten", action="store_true", help="record improvements to existing complexity ceilings")
    args = parser.parse_args()
    if (args.base_repo or args.tighten) and args.naming_only:
        parser.error("--base-repo and --tighten require --adapters")

    repo = args.repo.resolve(strict=True)
    policy = repo / POLICY
    deadline = time.monotonic() + (600 if args.base_repo else 420)
    try:
        pitlord = executable(args.pitlord, "pitlord")
        if args.naming_only:
            check_naming(repo, pitlord, deadline)
            return 0
        lexicon = executable(args.lexicon, "lexicon")
        arcana = executable(args.arcana, "arcana")
        base = args.base_repo.resolve(strict=True) if args.base_repo else None
        if base:
            if base == repo:
                raise ValueError("Use a separate base checkout for the layer comparison")
            check_ceilings(repo, base)
        print(run([pitlord, "validate", "--policy", str(policy)], repo, deadline), end="")
        adapters = args.adapters.resolve(strict=True)
        snapshot = build_snapshot(repo, lexicon, arcana, adapters, deadline)
        common = ["--repo", str(repo)]
        graph_args = [*common, "--snapshot", str(snapshot)]
        analysis = run([pitlord, "analyze", *graph_args, "--policy", str(policy), "--scope", "crates",
                        "--relations", "imports,depends-on", "--ownership-kinds", "file", "--format", "json"], repo, deadline)
        require_evidence(json.loads(analysis), policy.with_name("semantic.json"))
        check = [pitlord, "check", *graph_args, "--policy", str(policy)]
        if not args.tighten:
            check.append("--no-tighten")
        print(run(check, repo, deadline), end="")
        if base:
            before = build_snapshot(base, lexicon, arcana, adapters, deadline)
            print(run([pitlord, "diff", "--full", *common, "--policy", str(policy.with_name("layers.json")),
                       "--before-snapshot", str(before), "--after-snapshot", str(snapshot)], repo, deadline), end="")
            check_scan_regressions(pitlord, base, before, repo, snapshot, deadline)
        else:
            print("Supply --base-repo to compare layer violations and scan findings.")

        return 0
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.CalledProcessError) as error:
        print(error, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
