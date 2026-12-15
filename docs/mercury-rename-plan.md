# Mercury rename plan

[Mercury documentation](INDEX.md)

## Purpose

Use Mercury naming across the app, commands, packages, and first-party source while preserving existing installs, saved data, and upstream interoperability. Keep historical Hermes references in documentation and allow the exact non-documentation references that a supported contract still requires.

## Overview

[PR #396](https://github.com/itsflownium/mercury-hermes-rust-rewrite/pull/396) shipped the native rename in [Mercury v0.3.1](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.3.1). The steps below record the rollout and its original audit counts. The repository remains at [itsflownium/mercury-hermes-rust-rewrite](https://github.com/itsflownium/mercury-hermes-rust-rewrite). For an existing installation, follow [Upgrade an existing installation](local-runtime.md#upgrade-an-existing-installation).

The audit at `5b0ad861d2` found 491 tracked text files and four tracked paths containing `hermes`, case-insensitively. Of those files, 438 were outside Markdown. Lexicon and Arcana synced the same Rust snapshot, `sha256:80514a6c6f1a984bcc082e47404733134e4a2d520bf0f74d01a044eba37b9dbd`. Pitlord verified 527 files across 12 ownership areas and passed all 13 rules. Arcana found 387 nodes with the old name, including 342 imports, and traced 52 dependency edges to named targets. Every resolved consumer in the naming query already appeared in the text scan. [Standards workflow](../.github/workflows/standards.yml) · [Semantic check](../scripts/check_semantic_architecture.py)

The planning base `9172e73beb` has 496 matching tracked text files, 441 outside Markdown, and the same four matching paths. It adds the first-party `hermes-warlock-tools` crate to the 15 marked packages on the audited commit. Include Warlock's feature edges and the MCP hooks compatibility fixture when repeating the semantic and text inventory on the implementation base. [Warlock crate](../crates/support/warlock/Cargo.toml) · [MCP client](../crates/engine/src/mcp.rs)

### Naming contract

| Surface | Target |
| --- | --- |
| Product and shipped launchers | Mercury, `mercury` on Linux, `Mercury.exe` on Windows, and `Mercury.app` with `Contents/MacOS/mercury` on macOS |
| First-party Rust and helper commands | `Mercury` types, `mercury-*` packages, `mercury-gateway`, `mercury-python-host`, and `mercury-cliproxyapi-*` |
| OS identity | `io.github.itsflownium.mercury` bundle and Linux desktop ID, `mercury-desktop` Debian package, and `mercury://` launch and sign-in |
| Release assets | `Mercury-windows-AMD64-setup.exe`, `Mercury-windows-AMD64.zip`, `Mercury-macOS.dmg`, `Mercury-macOS.zip`, `Mercury-linux-x86_64.tar.gz`, and `Mercury-linux-amd64.deb` |
| Native configuration | `MERCURY_DATA_DIR`, `MERCURY_BASE_URL`, `MERCURY_MODEL`, `MERCURY_API_KEY`, and corresponding `MERCURY_*` build and gateway keys |
| Native persistence | Mercury application data root and credential namespace, `.mercury-bot-owner.json`, `*.mercury-native.json`, `*.mercury-profile.tar.gz`, and JSON format ID `mercury.native.profile-backup` |
| GitHub repository | Proposed `itsflownium/mercury`, subject to availability and an owner or admin rename |

### 1. Install the Pitlord gate before the rename sweep

Add a Mercury-local naming policy to the Standards workflow. Use `forbid_content` with `(?i)hermes` and case-insensitive `forbid_path` globs on tracked paths. Start with a baseline scoped to the naming rules. Check added and edited lines and renamed paths during the rollout because the pinned baseline fingerprints evidence by location. [Standards workflow](../.github/workflows/standards.yml)

Record each exception's exact path, necessary literal, reason, and removal condition where applicable. The pinned content rule excludes whole paths, so put required names in focused adapters, fixtures, notices, and policy data.

| Exception | Allowed scope |
| --- | --- |
| Historical and upstream documentation | Project history, upstream references, and migration instructions |
| Upstream interoperability | Exact `hermes-gateway-v1` and gateway ticket strings, stock SSH discovery, stock `HERMES_HOME` and `~/.hermes`, `hermes_cli`, `@hermes/plugin-sdk`, MCP `capabilities.experimental.hermes.hooks`, catalog URLs and skill IDs, and fixtures for those contracts |
| Native upgrade support | Legacy configuration aliases, existing profile and vault lookups, saved SSH and catalog fields, legacy REST session source values, backup readers, and transitional installer and download names |
| Attribution | Required third-party copyright and source notices in neutral filenames |
| Pinned dependency | Only the exact external `glib` Git source in the Cargo manifest, lockfile, dependency allowlist and RustSec audit until an equivalent neutral source is verified |
| Enforcement | The naming pattern, exception data, and temporary baseline metadata |

Verify that the gate rejects mixed-case names, newly renamed paths, and new violations at previously baselined locations. Verify that its scoped exceptions pass. Run the pinned Pitlord policy and keep the naming baseline scoped to the transition. [Pitlord policy](../tools/pitlord/policy.json)

### 2. Ship the compatibility bridge

Publish the bridge under the exact artifact names existing clients expect. The updater selects the newest release and looks for a platform asset by exact filename. Teach the bridge to prefer a valid Mercury asset and accept its legacy counterpart. Preserve download URL and checksum validation. Test the bridge from an already shipped build. [Updater](../crates/desktop/src/updates.rs)

Give explicit flags their existing precedence. Use the new Mercury env key when it is present and fall back to the legacy key when absent. Report invalid new values directly. Keep gateway server, client, and dashboard session tokens distinct, for example `MERCURY_GATEWAY_SERVER_TOKEN`, `MERCURY_GATEWAY_TOKEN`, and `MERCURY_DASHBOARD_SESSION_TOKEN`. Treat the stock home and plugin environment as upstream contracts. [Gateway CLI](../crates/gateway/src/owner/cli.rs)

Add compatibility readers before switching writes:

- Accept legacy and Mercury backup format IDs and both profile archive suffixes. Preserve archive validation and the existing profile import staging. [Native backups](../crates/library/src/native_backup.rs) · [Profile import](../crates/library/src/profiles.rs)
- Read `ssh.hermes_path` in `connection.json` as a legacy alias for `ssh.agent_path`. Write `agent_path` only. Test that a saved custom path reaches the SSH probe and tunnel launcher, including paths containing spaces. Keep the stock CLI command in the interoperability exception. [Connection settings](../crates/desktop/src/connections/mod.rs) · [SSH tunnel](../crates/desktop/src/ssh_tunnel.rs)
- Read the existing catalog tag `"kind":"hermes"` and write `"kind":"upstream"` for imported chat provenance. Preserve `"source":"hermes"` and its filters on the existing REST compatibility surface. Test that imported chats still open, deduplicate, and appear in filtered lists. [Session source](../crates/library/src/lib.rs) · [REST source mapping](../crates/gateway/src/rest.rs)
- Verify discovery and hook execution with the existing MCP namespace and with the bundled Python host. Include the Warlock-enabled build and fixture in the compatibility check. [MCP client](../crates/engine/src/mcp.rs) · [Warlock fixture](../crates/engine/tests/warlock.rs)

### 3. Migrate native state before switching defaults

Resolve explicit data overrides and recognize an existing native install before initializing the Mercury root. Quiesce the old gateway, acquire the existing ownership locks, and validate migrated state before publishing or reopening it. Support retry and recovery after a partial migration. Surface a conflict if both roots already contain data and preserve a recoverable copy until cutover succeeds. Gateway profile IDs derive from canonical paths, so verify ownership and Reliquary bindings after a move. [Native data root](../crates/engine/src/history.rs) · [Gateway profile identity](../crates/gateway/src/owner/mod.rs)

Preserve chats, projects, skills and approvals, bots, scheduled work, connection settings, and credentials. Validate the legacy bot ownership marker before adopting the new one. Read existing vault entries within their account scope and edit them in their original store to preserve platform access controls and rollback. New entries use the Mercury service. If a Mercury entry appears while an older credential is open, reopen the credential before editing it. Fresh installs and new backups write Mercury names. Keep protections for sensitive paths in both profile layouts. [Bot ownership](../crates/library/src/bots.rs) · [Credential vault](../crates/desktop/src/vault.rs)

### 4. Sweep first-party code, copy, and commands

Rename the first-party packages, Rust identifiers, import paths, Cargo features, lockfile entries, artifact lookups, and test executable references as one buildable change. Update the CLIProxyAPI and Warlock feature paths and name-based checks alongside the package names. Update the internal CLI help, launch and probe strings, build keys, status reports, and CI scripts.

Replace the welcome wordmark with Mercury artwork. Update onboarding, About, window titles, notifications, built-in personas, generated prompts, and current docs and examples. Use the approved Mercury icon for the branded surfaces and use Mercury commands in new instructions. [Mercury icon](../assets/icon.png) · [Welcome screen](../crates/desktop/src/welcome.rs) · [Crate boundary check](../scripts/check_crate_boundaries.py)

### 5. Cut over installers, releases, and repository URLs

Use the existing Windows installer `AppId` to identify upgrades and update shortcuts, file paths, and uninstall metadata. Coordinate the macOS bundle and executable names with signing and permissions. Align the Linux package, icon, desktop entry, notification identity, and Wayland application ID. Exercise the Debian upgrade from `hermes-rust` to `mercury-desktop`. Verify `mercury://` launch and browser sign-in on all three platforms. [Windows installer](../packaging/windows/mercury.iss) · [macOS package](../scripts/package-macos.sh) · [Linux package](../scripts/package-linux.sh)

Publish both filename sets during the transition. Test the legacy-named files with old updaters and scripted installs, including the archive layout they expect. Update package smoke tests, daily prerelease asset collection, and signing paths with the cutover. [Release workflow](../.github/workflows/daily-prerelease.yml) · [Build workflow](../.github/workflows/build.yml)

Rehome the pinned `glib` patch to a neutral source URL and verify the pinned source before updating the manifest, lockfile, and dependency source allowlist. Coordinate the GitHub slug change with an owner or admin. The updater already lists releases by numeric repository ID. Update the remaining release links, issue templates, notices, and local remotes against the chosen slug. [Cargo patch](../Cargo.toml) · [Allowed dependency sources](../deny.toml) · [GitHub rename permissions](https://docs.github.com/en/repositories/creating-and-managing-repositories/renaming-a-repository)

### 6. Verify and make the gate permanent

- Run `cargo test --locked --workspace` and the affected feature builds. Refresh Lexicon and Arcana with the pinned tools, rerun the naming query, and confirm that Cargo and Rust references resolve to Mercury names with the same ownership and allowed dependency boundaries. Keep required upstream and migration literals in the approved exception paths.
- Smoke-test fresh installs and in-place upgrades on Windows, macOS, and Linux. Exercise old-to-new auto-update, install and launch identity, profile migration and recovery, credential access, and restore from existing backups. Verify that the Mercury config key wins if both names are configured.
- Run stock gateway, Python plugin, SSH, and MCP compatibility fixtures. Verify catalog provenance, REST session filters, and Warlock hook handling.
- Check installed names, help and version output, release metadata, and new files. Remove the naming baseline once the tracked text and path scan passes. Retire transitional aliases and artifact names after the supported upgrade window and document the manual upgrade route for older builds.

### Implementation checkpoint

The implementation base `58da297aba` had 521 matching text files, four matching paths and 407 matching Rust nodes. Its 58 incoming dependency edges and 58 import edges revealed no consumers outside the text inventory. Commit `005feba253` installed the naming gate before the sweep. The temporary baseline was retired after a zero-suppression run. The [exception registry](../tools/pitlord/naming-exceptions.json) now limits each allowance by path, exact literal and count, with a reason and retirement condition.

| Check | Local result |
| --- | --- |
| Tracked paths and text | Zero matching paths. Of 213 matching text files, 59 are Markdown, two define enforcement and 152 have approved exceptions. The registry covers 873 occurrences in 419 entries, including all 25 environment aliases, the upstream SSH profile restriction, the stock session export filename, MCP hook names, the Reliquary replay and move APIs and the stock Bot Chat alias. |
| Lexicon and Arcana | Snapshot `sha256:c604ced93e97fc6f25bca1832d4be9504a48242b3c35070318d58b38fc543535` has three remaining matching nodes, all imports of external Reliquary types. The adapter exposes neutral aliases. No incoming dependency or import edge targets those nodes. |
| Pitlord | All 13 architecture rules passed across 584 owned files in 12 areas. All 45 area dependency pairs were preserved. |
| Mutation testing | PR #396 routes changed native calls to their target operating systems. Local discovery verified all 813 selected mutations were assigned once. The 752 shared cases run on Linux. The native jobs cover 23 Linux, 20 macOS and 18 Windows cases. |
| Cargo | All 17 packages use Mercury names. All 34 production and build edges, 53 edges including development dependencies, and 1,187 locked package versions were preserved. |
| Windows tests | The locked workspace with CLIProxyAPI gateway and Warlock enabled passed 2,168 tests with 30 ignored. A concurrent rebuild locked the gateway-core test binary. Its 271 tests passed on a separate run and are included in the total. All ten tests selected for the merge of `b847d35074` passed. A later run passed 44 focused tests for aliases, commands, credentials, imports, sign-in and desktop behavior. The live system credential-store test remained ignored. |
| Interoperability | Stock Node, Python, Ink and classifier fixtures passed against `caafe5389ae5`. The composer differential still reports the three pre-existing profile cases described below. |
| Windows staging | Both filename layouts passed help, version, license and bundled CPython 3.13.18 checks with local debug binaries. The embedded terminal reattached to the original shell and child after gateway restart. |

The pinned stock composer accepts an empty `profile`, reports malformed values with code 4001 and returns `profile_mismatch` for another profile. Mercury rejects empty or mismatched profile selectors with `unsupported_profile` and rejects malformed values with code -32602. These behaviors predate the rename. Preserve the [native profile contract](../crates/gateway/tests/shell_exec.rs) when interpreting the [differential check](../scripts/verify_stock_composer_shell.py).

## Related docs

- [Build, test, and release](development.md)
- [Verification and behavioral contracts](verification.md)
- [Local runtime, profiles, and backups](local-runtime.md)
- [Gateway API and headless operations](../crates/gateway/README.md)
- [Session storage and migration](../crates/library/README.md)
- [Pitlord operations](../tools/pitlord/README.md)

## Notes

The [glib backport](../Cargo.toml) stays at the existing external commit `036f8720136dac1200992639b648b968623e6583`, tree `999c295118614c63ec6119e073b18a8947ddc816`. This is the same tree as the temporary local copy at `79e4089e86`. The [audit](../scripts/audit-glib-backport.py) checks the source and version before applying the existing advisory exception. Retire the four URL allowances together when an equivalent neutral source is verified.

Keep the current repository links and both artifact sets until release owners confirm the new repository slug and upgrade window. Before publishing, verify signed packages on clean and existing Windows, macOS and Linux installations, including Debian replacement, OS credential prompts, protocol launch and browser sign-in. Exercise a shipped client through the bridge and retain a manual [upgrade and recovery route](local-runtime.md#upgrade-an-existing-installation) when aliases retire.
