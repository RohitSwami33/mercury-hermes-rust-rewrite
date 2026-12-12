# ADR-0003 – Run each Python plugin in its own host process

[Architecture decisions](INDEX.md)

- **Status** Accepted
- **Recorded** 2026-12-02
- **Owners** Python host, engine plugin runtime, and gateway profile services

## Purpose

Run supported Python plugin registrations while keeping interpreter and process lifecycle responsibilities separate from the native gateway and desktop.

## Overview

Python plugins have their own imports, dependency sets, callbacks, and shutdown work. Mercury exposes their registered capabilities to the native engine through a process contract.

## Decision

Start a dedicated `mercury-python-host` process for each loaded plugin. The host owns CPython and callback execution. The engine owns the MCP client, with the gateway controlling which profile services the plugin can invoke. Keep PyO3 within the host crate. Exchange version and capability information in the MCP initialization request.

## Consequences

### Ownership and dependencies

Engine and gateway callers interact through JSON-RPC over stdio. They own session state and provider selection. The process boundary isolates the interpreter lifecycle. Plugin code still runs with the invoking account's access.

### State, lifecycle, and operations

The host loads registrations before serving requests, separates protocol output from plugin logging, and runs cleanup on unload or stdin closure. Its request reader can accept cancellation and service replies while a tool is active. The gateway fences profile operations at its own boundary.

### Compatibility and migration

The host defaults to MCP `2025-06-18` and echoes a version supplied by the client. Update the host and engine handshake together when changing the process protocol. The supported Hermes registration surface is defined by the plugin guide and host implementation.

## Alternatives considered

Embedding CPython inside the native gateway would tie Python lifecycle and plugin failures to the profile owner process. Requiring a user-managed interpreter would add a dependency whose version and layout can differ from the plugin host build. The packaged subprocess keeps runtime selection and protocol compatibility explicit.

## Verification

- [Process tests](../../crates/python-host/tests/plugin.rs) cover framing, initialization, callback behavior, cancellation, and shutdown.
- The [Cargo direction check](../../scripts/check_crate_boundaries.py) protects direct ownership of PyO3.

## Related docs

- [Python host protocol](../../crates/python-host/README.md)
- [Python plugin guide](../../README.md#python-plugins)
- [Implementation and verification](../verification.md)

## Notes

Review the plugin and engine lifecycle together when changing initialization, request versioning, or which side provides profile authority.
