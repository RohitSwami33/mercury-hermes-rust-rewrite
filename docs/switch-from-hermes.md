# Switch from Hermes Agent to Mercury

[Mercury documentation](INDEX.md)

## Purpose

Try Mercury with a chat you already have, without replacing your Hermes installation or profile.

## Overview

Mercury’s desktop can copy individual chats from a Hermes history database. It leaves the original alone. The copy is independent: new messages in either app won’t show up in the other.

## Try it alongside Hermes

1. [Download the latest stable Mercury release](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest). On macOS, use the DMG to install `Mercury.app` beside `Hermes.app`; the legacy ZIP uses the old app name.
2. Finish any active Hermes turn. In Mercury’s local desktop, open **Import sessions** from the sidebar. Choose the original `state.db` from the Hermes profile you want to copy, then select **Read history**. The default is usually `~/.hermes/state.db` on macOS and Linux or `%LOCALAPPDATA%/hermes/state.db` on Windows. Named and custom profiles have their own [Hermes home](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/developer-guide/session-storage.md).
3. If you want the copy attached to a Mercury project, select that project before importing. Find the conversation, select **Import**, and check any warnings. Then select **Open imported chat**.
4. [Connect a provider](first-chat.md#connect-a-provider-and-send-a-message) before sending a new message. Check the copied conversation and the selected workspace first.

## What the desktop copies

| Item | What to expect |
| --- | --- |
| Chat history | Text and recorded tool history. Imported tool records do not carry approvals or rerun tools. |
| Attachments | The session picker does not restore attachments into the chat. Review the source archive if you need to inspect the original data. |
| Profiles and connections | The session picker does not move projects, persona, memory notes, skills, routines, provider settings or credentials. Choose your Mercury project and reconnect your accounts separately. |

For integration authors, the library also has a [whole-profile preview and import](../crates/library/README.md#preview-a-whole-hermes-profile). It can handle supported attachments, projects and profile files, but it is not what the desktop’s **Import sessions** button runs.

## Related docs

- [Desktop history import and its limits](../crates/library/README.md#manual-hermes-import)
- [Whole-profile recovery and rollback](local-runtime.md#recover-a-whole-profile-import)
- [Feature parity and compatibility limits](../FEATURE_PARITY.md)

## Notes

Keep the original Hermes profile. If you go back to Hermes after trying Mercury, any new Mercury turns stay in Mercury.
