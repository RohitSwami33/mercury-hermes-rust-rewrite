# The bundled plugin catalog

[Mercury documentation](INDEX.md)

## Purpose

Explain which plugins the plugin page offers without a network, where that list comes from, and what
reconciling it with an upstream checkpoint changed.

## Overview

The plugin page lists two catalogs. Hermes Agent publishes one at
`https://hermes-agent.nousresearch.com/docs/api/plugin-catalog.json`; Mercury fetches it on launch and
once a day, and caches it in the profile. A copy of that catalog ships inside the app as
`crates/engine/assets/catalog/plugins.json.gz`, so a profile that has never reached the endpoint, or
could not reach it that day, still has installable plugins with reviewed pins.

`crates/engine/src/plugins/updates.rs` owns both: `parse_live` reads the published JSON, `encode`
writes the cache form, `bundled` reads the asset, and `catalog` returns the rows the plugin page
shows — the cached copy when there is one, the bundled copy otherwise, minus the plugins the catalog
withdrew and the ones that do not run on this system.

## Exact contract

The asset and the cache hold the same nine-column table, one row per entry:

| Column | Meaning |
| --- | --- |
| 0 `name` | The canonical plugin ID, which is the catalog key — not the manifest's file name. |
| 1 `description`, 2 `category`, 3 `url` | What the card shows. `url` is the entry's `docs_url` when it is `https`, else its repository. |
| 4 `title` | The human name; the publisher leaves it empty when the ID is the name. |
| 5 `repo`, 6 `sha`, 7 `subdir` | The install pin: an `https://` Git URL, a 40-hex commit, and the folder inside the clone. |
| 8 `platforms` | The systems the plugin supports; missing, null or `[]` runs anywhere. |

A row is kept only when `valid_name` accepts the ID (at most 64 characters of `a-z 0-9 - . _`, no
`--`, no `..`, starting alphanumeric) and `PluginSource::from_catalog` accepts the pin. A value in
`platforms` that is not text is kept as `unrecognized`, so a malformed restriction stays a
restriction instead of reading as "runs anywhere".

The published catalog's `removed` list becomes the profile's withdrawal list. A withdrawal is
reported for an installed plugin and is never applied to a plugin that is not installed; an installed
copy is reported, never removed.

## The reconciled slate

The snapshot is reconciled entry by entry against upstream `hermes-agent` at the audited checkpoint
`56b897886c`. From the previous snapshot (2,899 rows, published 2026-12-06T01:35:58Z) to this one
(3,063 rows, published 2026-12-12T15:31:50Z):

| Class | Entries | What it is |
| --- | ---: | --- |
| Added | 165 | 150 canonical IDs published since the previous snapshot, plus 15 IDs that use underscores — `hermes_otel`, `cjk_sanitizer`, `plugin_foundry`, … — which an older reader dropped and this one offers again. |
| Revised | 200 | 195 pin moves, 2 pin moves that also narrowed or widened `platforms`, 1 pin move that also renamed the repository (`acedatacloud`), 1 that also renamed repository and folder (`chime-scheduler`), 1 that also moved the folder (`opendockit`). |
| Withdrawn | 1 | `hermes-kame-provider`, whose manifest upstream deleted on 2026-12-07 without adding it to `removed.yaml`. |

Of the 165 added entries, 99 contribute no code (a package of skills and MCP configuration), 21
tools, 25 tools and hooks, 3 tools, hooks and middleware, 15 hooks, and 2 hooks and middleware. 162
are community, 3 official, and 32 declare a required environment variable. 136 run on every system;
the rest are restricted to one or two of Linux, macOS and Windows. Every added and revised pin, 365
in all, names a commit that exists in its repository.

The catch-up range that produced the issue, `dbe8d791fa..56b897886c`, changes 905 paths under
upstream's `plugin-catalog/`: 507 added manifests, 395 revised, 3 deleted. The added figure overstates
what is new, because the audited base predates the previous snapshot — 357 of those 507 manifests key
a plugin the snapshot already carried at the same pin, and only 150 introduce an ID it did not have.
Two added files also carry a slug that is not their ID (`hermes-hostd.yaml` for `hostd-client`,
`hermes-loop-brake.yaml` for `loop-brake`), which is why the reconciliation matches on the `name`
field rather than the file name.

## Intentional differences from the upstream checkpoint

| Difference | Why it is deliberate |
| --- | --- |
| `google` is pinned to `b39209a8d9` (1.1.0), one commit past the checkpoint's `006253fa6f` (1.0.2) | Upstream re-pinned it in `7cb8b8e328` after the audited commit. The snapshot follows the published catalog, so offline and live agree and the first refresh has nothing to move. |
| `tier`, `requires_hermes`, `image`, `screenshots`, `version` and the capability lists are not rows | Mercury installs from a pin and shows what the card needs. The publisher omits default `tier`/`category` values from the payload, so those columns stay empty for newer entries rather than being invented. |
| A manifest's file name is not a plugin ID | The published catalog keys entries by `name`; two files say otherwise. Matching on the file name would silently drop both plugins. |
| `hermes-kame-provider` disappears without a withdrawal notice | Upstream removed the manifest instead of listing it in `removed.yaml`. Mercury can only report what the catalog marks, so the entry stops being offered and an installed copy keeps running at its pin. |
| A catalog entry that moves repository or folder is not migrated automatically | An update only ever re-pins inside the source a person reviewed. `pending` skips a row whose repository or folder differs, matching the installer's refusal, so the user reviews the new source and reinstalls. |
| The snapshot keeps other systems' plugins | It serves a fresh profile on Linux, macOS and Windows; the platform filter is applied when rows are read (`Row::runs_here`), not when the asset is written. |

## Regenerating the snapshot

A downloaded catalog is mapped by `parse_live`, filtered by `valid_name` and `PluginSource`, and
written by `encode`, without the host-platform filter. The builder is an ignored test beside the code
it reproduces. From the repository root, with the download saved as `plugin-catalog.json`, run

```sh
MERCURY_CATALOG_JSON="$PWD/plugin-catalog.json" MERCURY_CATALOG_ASSET="$PWD/crates/engine/assets/catalog/plugins.json.gz" \
  cargo test --locked -p mercury-engine --lib refresh_the_bundled_catalog_from_a_download -- --ignored --nocapture
```

Two runs over one download produce byte-identical output. The current asset is
`sha256 58ab291e36f3d3aad0afc8cb39636642711e63c074921e53d0a9fb2ef30b3053` (1,506,176 bytes).

To reconcile a new checkpoint, download the published catalog, diff its `name`/`repo`/`sha`/`subdir`/
`platforms` against the asset, and check each added or moved pin names a real commit. Then regenerate,
update the counts in `the_bundled_catalog_is_the_reconciled_slate`, and record any difference from the
checkpoint in the table above.

## Diagnostics and failure behavior

- A fetched catalog that does not parse leaves the cached copy and the pins in place and reports
  `catalog_error`; nothing is installed from a catalog that failed to read.
- An unchanged catalog costs one conditional request: the stored `etag` is sent and a `304` keeps the
  cache.
- An empty catalog is rejected rather than stored, because it would hide every plugin.
- A failed update leaves the existing installation in place and does not stop the plugins after it.

## Tests that guard it

`crates/engine/src/plugins/updates/catalog_tests.rs` exercises the slate offline: the row count and
the official, added, withdrawn and cross-platform entries; canonical IDs that differ from their
manifest file name; an install from the snapshot with no fetched catalog; a moved pin that updates a
switched-off installation and keeps it off; the withdrawn entry that is no longer offered while its
install is left alone; a row that moved repository or folder and is therefore not updated; a refresh
that moves no pin and rewrites no record; and the platform selection the refreshed declarations
produce on this system.

## Related docs

- [Implementation coverage and behavioral contracts](verification.md)
- [Find the code for a change](maintainer-map.md)

## Notes

The reconciliation was taken for a profile that has no network: the plugin page, the installer and the
daily refresh all read the same row shape, so the tests exercise them at the engine boundary. The
desktop plugin page itself is unchanged and was not rebuilt for this snapshot.
