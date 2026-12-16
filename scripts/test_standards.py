#!/usr/bin/env python3
"""Exercise Cargo, naming and Rust source boundaries on small repositories."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch

from check_crate_boundaries import check, read_metadata
from check_semantic_architecture import RATCHET, ROOT, build_snapshot, check_ceilings, check_naming, check_scan_regressions


class GlibBackport(unittest.TestCase):
    def test_only_the_pinned_source_gets_the_exception(self):
        audit = runpy.run_path(str(ROOT / "scripts/audit-glib-backport.py"))
        with patch("subprocess.run") as run:
            run.return_value.returncode = 0
            audit["main"]()
            self.assertIn("RUSTSEC-2024-0429", run.call_args.args[0])
            run.reset_mock()
            manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
            lock = (ROOT / "Cargo.lock").read_text(encoding="utf-8")
            other_source = lock.replace(audit["BACKPORT_SOURCE"], "git+https://example.org/other.git")
            with patch.object(Path, "read_text", side_effect=[manifest, other_source]):
                with self.assertRaisesRegex(SystemExit, "pinned Git source"):
                    audit["main"]()
            self.assertNotIn("--ignore", run.call_args.args[0])


class Naming(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("PITLORD") or shutil.which("pitlord"), "needs pinned Pitlord")
    def test_tracked_naming_and_exact_exceptions(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            tools = repo / "tools/pitlord"
            tools.mkdir(parents=True)
            policy = tools / "naming.json"
            shutil.copyfile(ROOT / "tools/pitlord/naming.json", policy)
            legacy = json.loads(policy.read_text())["rules"][0]["regex"].removeprefix("(?i)")
            mixed = legacy.title()[:-1] + legacy[-1].upper()
            source = repo / "adapter.rs"
            registry = tools / "naming-exceptions.json"
            registry.write_text("[]")
            source.write_text(f"old {legacy}\n")
            (repo / "history.md").write_text(mixed)

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()

            def check_repo():
                check_naming(repo, os.environ.get("PITLORD", "pitlord"), time.monotonic() + 30)

            git("init", "-q")
            git("add", ".")
            with self.assertRaises(RuntimeError):
                check_repo()
            source.write_text(f"new {mixed}\n")
            with self.assertRaises(RuntimeError):
                check_repo()
            source.write_text("clean")
            git("mv", source.name, mixed + ".rs")
            with self.assertRaises(RuntimeError):
                check_repo()
            git("mv", mixed + ".rs", source.name)
            (repo / mixed).mkdir()
            git("mv", source.name, mixed + "/child.rs")
            with self.assertRaises((RuntimeError, ValueError)):
                check_repo()
            git("mv", mixed + "/child.rs", source.name)
            literal = legacy.upper() + "_HOME"
            registry.write_text(json.dumps([dict(path=source.name, literal=literal, count=1,
                                                 reason="stock config", remove_when="key retired")]))
            source.write_text(literal)
            check_repo()
            source.write_text(f"{literal} {mixed}")
            with self.assertRaises(RuntimeError):
                check_repo()
            source.write_text(f"{literal} {literal}")
            with self.assertRaisesRegex(ValueError, "expected"):
                check_repo()
            source.write_text(literal + "_SUFFIX")
            with self.assertRaisesRegex(ValueError, "expected"):
                check_repo()


class RustLayers(unittest.TestCase):
    policies = ROOT / "tools/pitlord"

    def test_layer_paths_follow_module_splits(self):
        for area in json.loads((self.policies / "layers.json").read_text())["areas"]:
            paths = {ROOT / path for path in area["paths"]}
            for module in {path.with_suffix("") for path in paths}:
                sources = {path for path in (module, module.with_suffix(".rs")) if path.exists()}
                self.assertTrue(sources, f"Stale module in {area['id']}: {module}")
                self.assertFalse(sources - paths, f"Missing paths in {area['id']}: {sources - paths}")

    def graph(self, repo, regression):
        modules = {
            "gateway": {"methods": "", "messaging": "", "auth": "crate::methods::dispatch();",
                        "bundled": "", "host": "crate::bundled::register();",
                        "session_loop": "crate::methods::dispatch();", "worker_executions": "crate::messaging::deliver();",
                        "session_export": "crate::auth::admit();"},
            "engine": {"plugins": "", "tools": "", "provider": "crate::plugins::load();",
                       "checkpoint": "crate::tools::execute();"},
            "desktop": {"ui": "", "remote": "", "session_catalog": "crate::ui::draw();",
                        "credential_files": "crate::remote::connect();"},
        }
        targets = {"methods": "dispatch", "messaging": "deliver", "auth": "admit", "bundled": "register", "plugins": "load",
                   "tools": "execute", "ui": "draw", "remote": "connect"}
        repo.mkdir()
        (repo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n')
        for crate, files in modules.items():
            src = repo / "crates" / crate / "src"
            src.mkdir(parents=True)
            (src.parent / "Cargo.toml").write_text(f'[package]\nname = "{crate}"\nversion = "0.1.0"\nedition = "2024"\n')
            (src / "lib.rs").write_text("".join(f"pub mod {name};\n" for name in files))
            for name, call in files.items():
                body = call if regression or name == "auth" else ""
                (src / f"{name}.rs").write_text(f"pub fn {targets.get(name, name)}() {{ {body} }}\n")
        return build_snapshot(repo, "lexicon", "arcana", Path(os.environ["LEXICON_ADAPTERS"]), time.monotonic() + 60)

    @unittest.skipUnless(os.environ.get("LEXICON_ADAPTERS"), "needs pinned Rust graph tools")
    def test_new_edges_fail_and_removal_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            before = self.graph(root / "before", False)
            after = self.graph(root / "after", True)
            common = ["--repo", str(root / "after"), "--format", "json"]
            diff = ["pitlord", "diff", "--full", *common, "--policy", str(self.policies / "layers.json")]
            added = subprocess.run([*diff, "--before-snapshot", before, "--after-snapshot", after],
                                   capture_output=True, timeout=60)
            self.assertEqual(added.returncode, 1, added.stderr)
            report = json.loads(added.stdout)
            self.assertEqual(report["summary"]["persistent"], 1)
            rules = json.loads((self.policies / "layers.json").read_text())["rules"]
            self.assertEqual({item["rule_id"] for item in report["introduced"]}, {rule["id"] for rule in rules})
            removed = subprocess.run([*diff, "--before-snapshot", after, "--after-snapshot", before],
                                     capture_output=True, check=True, timeout=60)
            self.assertEqual(json.loads(removed.stdout)["summary"]["resolved"], len(rules))
            hard = subprocess.run(["pitlord", "check", *common, "--snapshot", after,
                                   "--policy", self.policies / "semantic.json"], capture_output=True, timeout=60)
            self.assertEqual(hard.returncode, 1, hard.stderr)
            self.assertEqual({d["rule_id"] for d in json.loads(hard.stdout)["diagnostics"]},
                             {"gateway-core-stays-below-assembly", "session-export-uses-captured-data"})

    @unittest.skipUnless(os.environ.get("LEXICON_ADAPTERS"), "needs pinned Rust graph tools")
    def test_scan_ratchet_rejects_growing_fan_out_and_accepts_reduction(self):
        deadline = time.monotonic() + 60

        def graph(repo, degree):
            src = repo / "crates/engine/src"
            src.mkdir(parents=True)
            (src.parent / "Cargo.toml").write_text('[package]\nname = "engine"\nversion = "0.1.0"\n')
            peers = [f"peer{i}" for i in range(10)]
            (src / "lib.rs").write_text("".join(f"pub mod {name};\n" for name in ["common", "driver", *peers]))
            (src / "common.rs").write_text("pub fn tick() {}\n")
            for name in peers:
                (src / f"{name}.rs").write_text("pub fn run() { crate::common::tick(); }\n")
            calls = "".join(f"crate::{name}::run();\n" for name in peers[:degree])
            (src / "driver.rs").write_text("pub fn drive() {\n" + calls + "}\n")
            return build_snapshot(repo, "lexicon", "arcana", Path(os.environ["LEXICON_ADAPTERS"]), deadline)

        with tempfile.TemporaryDirectory() as directory:
            base, repo = Path(directory) / "base", Path(directory) / "repo"
            before, after = graph(base, 4), graph(repo, 5)
            with redirect_stdout(io.StringIO()) as output, self.assertRaisesRegex(RuntimeError, "pitlord.* exited with 1$"):
                check_scan_regressions("pitlord", base, before, repo, after, deadline)
            self.assertIn("measured=5, ceiling=4", output.getvalue())
            check_scan_regressions("pitlord", repo, after, base, before, deadline)

    @unittest.skipUnless(os.environ.get("LEXICON_ADAPTERS"), "needs pinned Rust graph tools")
    def test_knot_ratchet_accepts_partial_repair_and_rejects_new_cyclic_imports(self):
        deadline = time.monotonic() + 60

        def graph(repo, edges):
            src = repo / "crates/engine/src"
            src.mkdir(parents=True)
            (src.parent / "Cargo.toml").write_text('[package]\nname = "engine"\nversion = "0.1.0"\nedition = "2024"\n')
            (src / "lib.rs").write_text("".join(f"pub mod {m};\n" for m in "abcd"))
            for module in "abcd":
                (src / module).mkdir()
                targets = [dst for origin, dst in edges.split() if origin == module]
                imports = "".join(f"use crate::{dst}::Marker as {dst.upper()}Marker;\n" for dst in targets)
                uses = "".join(f"    let _ = {dst.upper()}Marker;\n" for dst in targets)
                (src / module / "mod.rs").write_text(imports + "pub struct Marker;\npub fn run() {\n" + uses + "}\n")
            return repo, build_snapshot(repo, "lexicon", "arcana", Path(os.environ["LEXICON_ADAPTERS"]), deadline)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            original = graph(root / "original", "ab bc ca cd da")
            smaller = graph(root / "smaller", "ab bc ca da")
            denser = graph(root / "denser", "ab bc ca cd da ac")
            check_scan_regressions("pitlord", *original, *smaller, deadline)
            for before, after, edge in [(smaller, original, "c/mod.rs -> crates/engine/src/d/mod.rs"),
                                        (original, denser, "a/mod.rs -> crates/engine/src/c/mod.rs")]:
                with redirect_stdout(io.StringIO()) as output, self.assertRaisesRegex(RuntimeError, "exited with 1$"):
                    check_scan_regressions("pitlord", *before, *after, deadline)
                self.assertIn(edge, output.getvalue())

    @unittest.skipUnless(os.environ.get("LEXICON_ADAPTERS"), "needs pinned Rust graph tools")
    def test_complexity_ceiling_only_moves_down(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            source = repo / "crates/engine/src/lib.rs"
            source.parent.mkdir(parents=True)
            (source.parents[1] / "Cargo.toml").write_text('[package]\nname = "engine"\nversion = "0.1.0"\n')
            source.write_text("pub fn choose() {\n" + "    if true {}\n" * 26 + "}\n")
            snapshot = build_snapshot(repo, "lexicon", "arcana", Path(os.environ["LEXICON_ADAPTERS"]), time.monotonic() + 60)
            ratchet = repo / RATCHET
            ratchet.parent.mkdir(parents=True)
            key = "crates/engine/src/lib.rs#choose"
            check = ["pitlord", "check", "--repo", repo, "--snapshot", snapshot,
                     "--policy", self.policies / "semantic.json", "--format", "json"]
            for entries in ({}, {key: 26}):
                ratchet.write_text(json.dumps({"version": 1, "entries": entries}))
                rejected = subprocess.run(check, capture_output=True, timeout=60)
                self.assertEqual(rejected.returncode, 1, rejected.stderr)
                self.assertEqual(json.loads(rejected.stdout)["diagnostics"][0]["rule_id"], "rust-function-complexity")
            ratchet.write_text(json.dumps({"version": 1, "entries": {key: 28}}))
            subprocess.run([*check, "--no-tighten"], check=True, capture_output=True, timeout=60)
            self.assertEqual(json.loads(ratchet.read_text())["entries"], {key: 28})
            subprocess.run(check, check=True, capture_output=True, timeout=60)
            self.assertEqual(json.loads(ratchet.read_text())["entries"], {key: 27})
            base = repo / "base"
            (base / RATCHET).parent.mkdir(parents=True)
            for entries in ({}, {key: 26}):
                (base / RATCHET).write_text(json.dumps({"version": 1, "entries": entries}))
                with self.assertRaisesRegex(ValueError, "complexity ceilings"):
                    check_ceilings(repo, base)


class CrateBoundaries(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.members = []
        self.package("engine", "mercury-engine", 'model = { package = "mercury-engine-model", path = "../engine-model" }')
        self.package("engine-model", "mercury-engine-model")
        self.package("library", "mercury-library", 'model = { package = "mercury-storage-model", path = "../storage-model" }')
        self.package("storage-model", "mercury-storage-model")
        self.package("gateway", "mercury-gateway", 'matrix = { package = "mercury-matrix-plugin", path = "../plugins/matrix" }')
        self.package("gateway/core", "mercury-gateway-core")
        self.package("plugins/matrix", "mercury-matrix-plugin", 'core = { package = "mercury-gateway-core", path = "../../gateway/core" }\nmercury-matrix-protocol = { path = "protocol" }')
        self.package("plugins/matrix/protocol", "mercury-matrix-protocol")
        self.package("plugins/slack", "mercury-slack-plugin")
        self.package("telegram", "mercury-telegram", 'engine = { package = "mercury-engine", path = "../engine" }')
        self.members_written()

    def members_written(self):
        (self.root / "Cargo.toml").write_text(
            f'[workspace]\nmembers = {json.dumps(self.members)}\nresolver = "2"\n',
            encoding="utf-8",
        )

    def package(self, directory, name, dependencies=""):
        self.members.append(f"crates/{directory}")
        package = self.root / "crates" / directory
        (package / "src").mkdir(parents=True, exist_ok=True)
        (package / "src" / "lib.rs").write_text("pub struct Fixture;\n", encoding="utf-8")
        (package / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n\n[dependencies]\n{dependencies}\n',
            encoding="utf-8",
        )

    def append(self, directory, declaration):
        with (self.root / "crates" / directory / "Cargo.toml").open("a", encoding="utf-8") as manifest:
            manifest.write(declaration + "\n")

    def findings(self):
        return check(read_metadata(self.root))[2]

    def test_allows_new_adapter_and_foundation_crates(self):
        self.assertEqual(self.findings(), [])

    def test_rejects_transitive_and_peer_coupling(self):
        self.append("storage-model", 'transport = { package = "mercury-telegram", path = "../telegram", optional = true }')
        self.append("plugins/matrix", '\n[target.\'cfg(windows)\'.build-dependencies]\nslack = { package = "mercury-slack-plugin", path = "../slack" }')
        self.assertEqual(self.findings(), [
            "Foundation reaches an integration: mercury-library -> mercury-storage-model -> mercury-telegram",
            "Gateway core or adapter reaches a stock adapter or assembly: mercury-matrix-plugin -> mercury-slack-plugin",
        ])

    def test_launcher_and_provider_stay_outside_the_adapter_graph(self):
        self.package("providers/cliproxyapi", "mercury-cliproxyapi-plugin")
        self.package("providers/cliproxyapi-launcher", "mercury-cliproxyapi-launcher", 'gateway = { package = "mercury-gateway", path = "../../gateway", optional = true }')
        self.members_written()
        self.assertEqual(self.findings(), [])
        self.append("plugins/slack", 'launcher = { package = "mercury-cliproxyapi-launcher", path = "../../providers/cliproxyapi-launcher" }')
        self.append("plugins/slack", 'provider = { package = "mercury-cliproxyapi-plugin", path = "../../providers/cliproxyapi" }')
        findings = self.findings()
        self.assertIn(
            "Gateway core or adapter reaches a stock adapter or assembly: mercury-slack-plugin -> mercury-cliproxyapi-launcher",
            findings,
        )
        self.assertIn(
            "Gateway core or adapter reaches a concrete provider: mercury-slack-plugin -> mercury-cliproxyapi-plugin",
            findings,
        )

    def test_a_concrete_provider_stays_below_the_assemblies(self):
        self.package("providers/cliproxyapi", "mercury-cliproxyapi-plugin")
        self.members_written()
        self.append("providers/cliproxyapi", 'gateway = { package = "mercury-gateway", path = "../../gateway" }')
        self.append("providers/cliproxyapi", 'slack = { package = "mercury-slack-plugin", path = "../../plugins/slack" }')
        findings = self.findings()
        self.assertIn("Concrete provider reaches an integration or assembly: mercury-cliproxyapi-plugin -> mercury-gateway", findings)
        self.assertIn("Concrete provider reaches an integration or assembly: mercury-cliproxyapi-plugin -> mercury-slack-plugin", findings)

    def test_provider_helpers_cannot_pull_in_another_provider(self):
        self.package("providers/first", "first", 'protocol = { path = "protocol" }')
        self.package("providers/first/protocol", "protocol")
        self.package("providers/second", "second")
        self.members_written()
        self.assertEqual(self.findings(), [])
        self.append("providers/first/protocol", 'peer = { package = "second", path = "../../second", optional = true }')
        self.assertEqual(self.findings(), [
            "Concrete provider reaches an integration or assembly: first -> protocol -> second",
            "Concrete provider reaches an integration or assembly: protocol -> second",
        ])

    def test_native_speech_stays_independent_of_hosts(self):
        self.package("native-speech", "mercury-native-speech", 'mercury-gateway = { path = "../gateway" }')
        self.members_written()
        self.assertIn("Foundation reaches an integration: mercury-native-speech -> mercury-gateway", self.findings())

    def test_skips_test_only_direction_and_checks_python_aliases(self):
        self.append("library", '\n[dev-dependencies]\ntelegram = { package = "mercury-telegram", path = "../telegram" }')
        self.assertEqual(self.findings(), [])
        self.append("library", 'python-ffi = { package = "pyo3", version = "0.30" }')
        self.assertEqual(self.findings(), ["mercury-library: only mercury-python-host can declare pyo3"])


if __name__ == "__main__":
    unittest.main()
