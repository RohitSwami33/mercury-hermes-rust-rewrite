#!/usr/bin/env python3
"""Exercise the contributor-facing Cargo boundary rules with real manifests."""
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
from check_semantic_architecture import ROOT, check_naming


class MutationDiff(unittest.TestCase):
    def test_inline_native_code_is_routed_once_to_its_own_runner(self):
        import re
        shards = runpy.run_path(str(ROOT / "scripts/mercury-mutation-diff.py"))["shards"]
        source = 'fn common() {}\n' + ''.join(
            f'#[cfg(target_os = "{os}")]\nmod keychain {{\n    fn read() {{}}\n}}\n'
            for os in ("linux", "macos", "windows"))
        path = "crates/desktop/src/vault.rs"
        mutations = [dict(file=path, name=f"{path}:{n}:4: replace", span={"start": {"line": n}})
                     for n in (1, 4, 8, 12)]
        with patch.object(Path, "read_text", return_value=source):
            jobs = shards(mutations)
        for mutant, group in zip(mutations, ("shared", "linux", "macos", "windows")):
            self.assertEqual([j["group"] for j in jobs
                              if bool(re.match(j["pattern"], mutant["name"])) == (j["filter"] == "--re")], [group])

    def test_only_pure_rust_identifier_renames_are_omitted(self):
        rules = runpy.run_path(str(ROOT / "scripts/mercury-mutation-diff.py"))
        old = rules["OLD"]
        identifier = old.lower() + b"_engine::"
        header = b"diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n"
        pure = b"@@ -1 +1 @@\n-use " + identifier + b"Config;\n+use mercury_engine::Config;\n"
        mixed = b"@@ -8 +8 @@\n-" + identifier + b"load(1)\n+mercury_engine::load(2)\n"
        literal = b'@@ -11 +11 @@\n-"' + old + b'"\n+"Mercury"\n'
        add = b"@@ -13,0 +14 @@\n+run();\n"
        filtered = rules["filtered"]
        self.assertEqual(b"".join(filtered(header + pure)), b"")
        self.assertTrue(rules["mechanical"](b"    // Show " + old, b"    // Show Mercury"))
        self.assertFalse(rules["mechanical"](b'const LABEL: &str = "' + old + b'";', b'const LABEL: &str = "Mercury";'))
        edited = b'@@ -7,0 +8,1 @@\n+mercury_engine::load(2)\n@@ -10,0 +11,1 @@\n+"Mercury"\n'
        self.assertEqual(b"".join(filtered(header + pure + mixed + literal + add)), header + edited + add)
        deletion = b"@@ -3,2 +3 @@\n-check();\n-run();\n+run(2);\n"
        self.assertEqual(b"".join(filtered(header + deletion)), header + deletion)
        branch = b"@@ -1 +1,2 @@\n-if ok { run(); }\n+prepare();\n+run();\n"
        self.assertEqual(b"".join(filtered(header + branch)), header + branch)
        self.assertFalse(rules["mechanical"](b"<h1>" + old + b"</h1>", b"<h1>Mercury</h1>"))
        growing = b"@@ -8,2 +8,3 @@\n-" + identifier + b"load()\n-run()\n+mercury_engine::load()\n+run()?;\n+Ok(())\n"
        self.assertEqual(b"".join(filtered(header + growing)), header + b"@@ -8,0 +9,2 @@\n+run()?;\n+Ok(())\n")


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

    def test_skips_test_only_direction_and_checks_python_aliases(self):
        self.append("library", '\n[dev-dependencies]\ntelegram = { package = "mercury-telegram", path = "../telegram" }')
        self.assertEqual(self.findings(), [])
        self.append("library", 'python-ffi = { package = "pyo3", version = "0.30" }')
        self.assertEqual(self.findings(), ["mercury-library: only mercury-python-host can declare pyo3"])


if __name__ == "__main__":
    unittest.main()
