# Mercury documentation

- [Run your first chat](first-chat.md) to connect an account and find your way around the desktop.
- [Contribute a change](../CONTRIBUTING.md) to run a focused test and get a working checkout.
- [Find the code for a change](maintainer-map.md) by starting with the behavior you want to change.
- [Follow a chat through Mercury](architecture.md) to understand the desktop, gateway, engine, storage, and recovery.
- [Run and troubleshoot the app](local-runtime.md) for startup, configuration, profiles, logs, and backups.
- [Build, test, and ship](development.md) to see what CI checks and how to run the relevant parts.

- [Use local voice](native-voice.md) with local Rust transcription and a custom wake phrase.

- [Use Warlock](warlock.md) to index a project, trace a refactor, and review architecture policy.

- [Read the bundled plugin catalog](plugin-catalog.md) to see which plugins an offline profile offers and how the snapshot is reconciled.

## References

- [Gateway API and headless operations](../crates/gateway/README.md)
- [Messaging adapter contract](../crates/gateway/ADAPTER_CONTRACT.md)
- [Teams and gateway governance](teams-governance-spec-2026-12-02.md)
- [Python plugin host protocol](../crates/python-host/README.md)
- [Session storage and migration](../crates/library/README.md)
- [Implementation coverage and behavioral contracts](verification.md)
- [Pitlord operations](../tools/pitlord/README.md)

## Status and documentation

- [Current limits](limits.md)
- [Architecture decisions](decisions/INDEX.md)
- [Mercury rename plan](mercury-rename-plan.md) for naming, compatibility, and release order.
- [Backend parity plan](../BACKEND_PARITY_PLAN.md) and [historical gateway and terminal plan](../ONE-GATEWAY-HERDR-PLAN.md)
- [Documentation policy](documentation-policy.md) and [how to update documentation](documentation-procedure.md)
