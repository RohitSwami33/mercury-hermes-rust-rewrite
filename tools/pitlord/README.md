# Run Mercury's architecture checks

Start with the [dependency rules](../../docs/architecture.md#dependency-direction) and the [maintainer map](../../docs/maintainer-map.md) when changing an architectural seam.

## Crate direction

From the repo root, run:

```sh
python -B scripts/check_crate_boundaries.py
python -B scripts/test_standards.py
```

The check reads Cargo metadata without building or downloading dependencies. It checks production and build edges across declared targets and features. Tests may depend on fixtures at other boundaries. A crate split passes when the production dependency paths respect the same roles. A report includes the shortest forbidden path, including any intervening crate.

## Mercury naming

With the pinned Pitlord executable on PATH, run these checks from the repo root.

~~~sh
python -B scripts/test_standards.py Naming
python -B scripts/check_semantic_architecture.py --naming-only
~~~

The [naming rules](naming.json) check tracked file and directory names and non-Markdown text. Stage new and renamed paths before running locally. The wrapper builds a temporary tree from the working copies of Git-tracked files, keeping build outputs outside Pitlord's scan. It masks only [registered literals](naming-exceptions.json). Each entry needs an exact repo-relative path, case-sensitive literal, positive count, reason and removal condition. Longer literals match first. Include enough context to distinguish a required compatibility value from a new product name. Counts must match exactly, including after deleting an alias. When registering a test compatibility literal under `crates/engine/src/mcp_store.rs`, update `naming-exceptions.json` in the same change.

If a file split moves a registered literal, register it under the new path in the same change. Streaming responses and credential-throttle tests reuse the registered session headers. Update counts when you add a use or a test. For plugin tests moved to `crates/engine/src/plugins/tests.rs`, recount the source and destination together. Recount legacy path references in stored-session tests when moving them.

When moving [plugin catalog tests](../../crates/engine/src/plugins/updates/catalog_tests.rs), check the source and destination counts for upstream IDs and repository names. Keep exact identifiers from the [catalog](../../docs/plugin-catalog.md) and run the naming check on the staged paths before merging.

~~~json
{"path":"fixtures/stock.txt","literal":"HERMES_HOME","count":1,"reason":"Stock CLI configuration","remove_when":"Stock CLI retires this key"}
~~~

The [rename rollout](../../docs/mercury-rename-plan.md) started with a naming-only baseline. Both gates now run without a baseline. New paths, case variations and changed occurrences require review even when a file already contains an exception.

## Rust source boundaries

[Policy](policy.json) composes the shared adoption rules with [Mercury's source rules](semantic.json). File ownership follows the source roots. The gateway assembly includes the CLI, bundled registration and its integration tests. The gateway core contains the profile owner and shared messaging behavior. Stock adapters, the Reliquary adapter and shared Telegram transport have distinct responsibilities. The CLIProxyAPI provider and its launchers have separate ownership areas. The launcher crate assembles gateway and desktop binaries with the provider. Stock messaging adapters stay independent of both. New shared support files under `crates/` are covered when they are outside the named roles.

The source rules protect the foundation, restrict stock adapter imports and resolved calls into profile ownership and assembly code, and check cycles between declared areas. The owner rule also applies to calls through fully qualified Rust paths. Runtime lifecycle and persistence are covered by [behavioral tests](../../docs/verification.md). Each stock provider remains independent of other concrete providers through the Cargo check.

Build the exact source revisions specified in the [Standards workflow](../../.github/workflows/standards.yml). The workflow checks out the tools beside Mercury and builds Lexicon and Arcana with Rust and Pitlord with Go. The Lexicon–Arcana pin supplies the Tree-sitter Rust adapter, Cargo workspace import resolution, and support for indexed snapshots.

Run from the repo root with the pinned binaries on `PATH`. Set `LEXICON_ADAPTERS` to the absolute `lexicon/adapters` directory of the pinned tool checkout.

```sh
python -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS"
```

In PowerShell use `$env:LEXICON_ADAPTERS` in that invocation. Pass `--lexicon`, `--arcana`, and `--pitlord` to use explicit executable paths.

The wrapper validates policy, refreshes Rust facts, checks the synchronized snapshot and graph evidence, and runs Pitlord. The full check also keeps concrete adapters and host assembly out of gateway core and [session export](../../crates/gateway/src/session_export.rs) independent of runtime code. These rules always apply to the entire current graph. State stays in ignored `.lexicon/` and `.arcana/` directories. Each tool has 240 seconds, with 210 seconds for Pitlord graph requests. The overall bound is 420 seconds for one tree or 600 for a comparison.

## Layer regressions

Standards builds a second Rust graph from the PR base, the previous main revision on push, or the first parent on a manual run. `pitlord diff` applies the same [module rules](layers.json) to both graphs. Each new forbidden import or resolved call fails the comparison, even if another disappears. Removing an edge passes. Once the removal lands, adding it back fails. There is no checked-in list of allowed violations.

- Gateway authorization, session lifecycle, workers and messaging stay below server transport and RPC dispatch. Authorization and workers also stay independent of messaging.
- Engine provider protocols, context preparation and persistence keep execution of tools, plugins and inference outside those modules.
- Desktop state, local configuration and gateway communication stay independent of presentation. Local configuration stays independent of gateway communication.

Use a separate clean checkout or archive at the intended base revision to run the same comparison locally. Omitting `--base-repo` runs only the full-tree checks.

```sh
python -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS" --base-repo ../mercury-base
python -B scripts/test_standards.py RustLayers
pitlord scan --repo . --analyzers architecture
```

The workflow publishes the scan as `architecture-advisories`. Use its cycle, coupling, bypass and change-impact evidence to choose the next split. Findings are advisory. Inspect the named calls before changing code because tests and re-exports can appear in the graph.

The [workspace rules](semantic.json) own every Rust file under `crates/`. The layer rules cover selected module paths within those owners. Keep both the Rust file and its submodule directory in the matching area when splitting code. Add a failing example to [the Rust fixture](../../scripts/test_standards.py) for each new direction. Promote a clean boundary to the full check when it must hold everywhere.

When moving authentication test fixtures, move their registered wire literals to the new test path and recount them there.
Named MCP fixture exceptions cover the legacy environment aliases and the sealed token marker accepted by older profiles.
