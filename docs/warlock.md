# Warlock on Mercury

[Mercury documentation](INDEX.md)

## Purpose

Use Warlock to search declarations, trace graph effects, and review repository policy from a Mercury chat.

## Overview

The optional `warlock` build feature exposes 67 Rust operations. Native mode is the profile default. Warlock runs at the gateway in a native interactive chat with file tools enabled. It uses the selected checkout and the current profile's approval dialog. Active plugin tool-block hooks apply to both transports.

Mercury links Warlock v0.5.3 and uses the same release for its MCP server and CI checks.

## Set up a profile

Build the desktop with `cargo build --locked -p mercury-desktop --features warlock` or the gateway with `cargo build --locked -p mercury-gateway --features warlock`. Extract the matching Warlock v0.5.3 bundle for the gateway's OS and architecture. Keep the bundle layout so Lexicon can locate adapter runtimes. [Warlock release](https://github.com/Lokee86/warlock-toolchain/releases/tag/v0.5.3)

In **Capabilities → Tools**, enable Warlock and save the bundle directory. A headless operator sets the same values in the gateway profile's `agent-settings.json`.

```json
{
  "warlock": {
    "enabled": true,
    "bundle": "/absolute/path/to/warlock-bundle"
  }
}
```

Open the checkout root or an authorized Git worktree. From the chat, use `/warlock help` for the manual, or ask the agent to call `warlock_status` and `warlock_lexicon_doctor`. The agent can discover the six bundled skills through `skills_list`, filter by the `warlock` category, and open them with `skill_view` or `warlock_help`.

Archivist adds nine operations for documentation. Ask for `warlock_archivist_check` to inspect links and headings or `warlock_archivist_search` to find a section. Review the proposed paths before approving a move. Use `warlock_help` with the Archivist guide for indexing, recovery and review options.

## Use the MCP transport

Enable **Use MCP for Warlock** in **Capabilities → Tools**. Mercury starts the v0.5.3 executable from the bundle's `bin/` directory for the active checkout. A headless profile sets `warlock.use_mcp` to `true`. Set `warlock.mcp_executable` to an absolute executable path to use a separate build. Build it with `cargo build --locked -p warlock-mcp` from the Warlock revision pinned in Mercury. [Warlock source pin](../crates/support/warlock/Cargo.toml)

The profile setting takes effect on the next turn. Mercury checks the server's protocol version and all tool definitions before advertising its tools. Effectful calls use a single Mercury approval prompt. If startup or schema verification fails, use `warlock_status` to see the setup error and select native mode or correct the executable.

## Run a refactor review

Approve initialization for the active checkout. Keep the reported starting graph snapshot and resolve affected symbols and paths. After editing, approve an incremental scan and compare the two graph snapshots. Use Pitlord to evaluate the project policy and inspect introduced, resolved, and persistent findings. A denied or expired approval stops the effectful operation.

Use the manual in Capabilities or `/warlock help tools` to look up the tool inventory. Exports and saved reports land in the gateway profile's `warlock/artifacts` directory. The optional `consumer_presets` and `embedding_endpoint` fields select operator-managed consumer definitions and an embedding service for those workflows.

## Related docs

- [Capability and approval verification](verification.md)
- [Gateway commands](../crates/gateway/README.md#native-slash-commands)

## Notes

For local integration verification, set `WARLOCK_MCP_TEST_EXE` to the matching executable and run `cargo test --locked -p mercury-engine --features warlock --test warlock`. The fixture exercises denial, acceptance, and a switch back to native mode.
