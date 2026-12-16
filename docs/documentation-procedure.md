# Update Mercury's documentation

[Mercury documentation](INDEX.md)

## Purpose

Keep a contribution reproducible from a checkout when it changes a command, UI workflow or architecture boundary.

## Overview

Use the [maintainer map](maintainer-map.md) to find the relevant code, test, and documentation. Keep reader-facing instructions close to the task.

## Make the change

1. Check the current code and closest test. Update the owning page for any changed default, state transition, retry behavior, or user step.
2. Run the changed instructions or their focused test. If a user-visible flow changes, check the first-use guide and any screenshot of that step.
3. Update the [docs index](INDEX.md) and [verification map](verification.md) when a page or ownership boundary changes. Report the commands and outcomes in the pull request.

## Verify the change

```sh
python -B .standards/docs_policy/check.py --repo .
python -B scripts/check_docs.py
python -B .standards/docs_policy/check.py --repo . --changed-from origin/main
```

The change-impact check compares Git commits. Use the actual PR base, with history available, to check a committed change. The index, link and coverage rules are configured in [docs-standard.json](../docs-standard.json). Run relevant code tests through [development](development.md).

Use `scribe` from the [Warlock bundle](../scripts/fetch-warlock.sh) pinned by Standards. Run the check from the checkout root after changing links or navigation. It uses [archivist.toml](../archivist.toml) and stores its cache under `.warlock/archivist/`.

```sh
scribe check --repo .
scribe sync --repo . --dry-run
```

The second command previews optional index and link repairs. Review the preview before applying changes. CI only runs the check. It rejects broken targets, invalid section links, `DOC_ORPHAN` warnings and changes to authored files under `docs/`.

## Related docs

- [Documentation policy](documentation-policy.md)
- [Shared adoption instructions](../.standards/docs/adoption.md)

## Notes

Refresh the generated snapshot with the shared repository's [synchronization tool](../.standards/README.md). Check the resulting diff with the repository-local config.
