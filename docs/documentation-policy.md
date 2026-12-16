# Documentation policy

[Mercury documentation](INDEX.md)

## Purpose

Keep the instructions a contributor follows aligned with the code and tests.

## Overview

Mercury uses the shared [application profile](../.standards/docs/profiles.md) with stateful and protocol capabilities. The entry point is [CONTRIBUTING.md](../CONTRIBUTING.md). Current docs describe how to use and change the working product.

## Own the current answer

- Keep product and build entry points in the root README, gateway and library reference beside the owning crates, and cross-crate workflows under [docs](INDEX.md).
- For a guide, start with the task, give exact commands or UI labels, show a successful outcome and link to the owning reference. The first chat guides in [English](first-chat.md), [Simplified Chinese](first-chat.zh-CN.md) and [Traditional Chinese](first-chat.zh-TW.md) use that structure directly and are exempt from the reference-page section template.
- Give architecture decisions, limitations, planned work and past evidence clear labels. Route common change intents in the [maintainer map](maintainer-map.md). Update [verification](verification.md) when responsibility or a protected contract changes.
- Map production paths in [docs-standard.json](../docs-standard.json). Use focused change-impact rules for durable contracts and the checks protecting them.
- List new pages in the index. Add links from guides or references where readers would need the new page. [Archivist](../archivist.toml) checks local targets and section anchors. Mercury requires an incoming link for each documentation page.

## Related docs

- [Documentation procedure](documentation-procedure.md)
- [Shared standards](../.standards/docs/documentation-standard.md)

## Notes

The [backend parity plan](../BACKEND_PARITY_PLAN.md) owns planning. Existing test and build instructions stay with the repos and crates they describe.
