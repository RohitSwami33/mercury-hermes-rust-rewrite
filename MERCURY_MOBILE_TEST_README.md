# Mercury (`v0.3.1-main.1581`) × Hermes Mobile Test Report & Errors

**Tested:** 2026-12-15  
**Mercury Build:** Official pre-release `v0.3.1-main.1581` (`Mercury-macOS.zip` from `itsflownium/mercury-hermes-rust-rewrite`, running `Mercury.app/Contents/MacOS/mercury gateway`)  
**Mobile App:** Hermes Mobile (`ai.nousresearch.hermes.mobile`) on Android (`vivo I2302`)  
**Tunnel / Transport:** `adb reverse tcp:8765 tcp:8765` (`http://127.0.0.1:8765`, Sign-in method: **Token**)  
**LLM Backend:** Command Code Go subscription via local bridge tunnel (`~/.hermes/commandcode_bridge.py` on `http://127.0.0.1:8788/v1`, model `deepseek/deepseek-v4-flash`)

---

## 1. How the Command Code Go Bridge Tunnel Works with Mercury

Your `~/.hermes/config.yaml` uses a local Python proxy launched at login by `~/Library/LaunchAgents/ai.commandcode.hermes-bridge.plist`:

- **Process:** `/usr/bin/python3 ~/.hermes/commandcode_bridge.py --host 127.0.0.1 --port 8788`
- **Role:** Translates standard OpenAI `/v1/models` and `/v1/chat/completions` requests into Command Code's `https://api.commandcode.ai/alpha/generate` format so Hermes / Mercury can use your Command Code Go subscription.
- **Auth gotcha (`_api_key` in `commandcode_bridge.py`):** If a client sends an `Authorization: Bearer <token>` header whose value is anything other than `x`, `none`, `null`, or `dummy`, the bridge treats it as the upstream Command Code API key and **ignores** `~/.commandcode/auth.json`. Always pass `MERCURY_API_KEY=dummy` when pointing Mercury at `http://127.0.0.1:8788/v1`.
- **Plan limit observed:** `claude-haiku-5-5` returned `HTTP 502` wrapping upstream `403 FORBIDDEN`:
  > `MODEL_NOT_IN_PLAN: Claude Haiku 5.5 available in GOAT and above plans or extra on demand usage`
  
  Using `deepseek/deepseek-v4-flash` (configured as `commandcode` default in `~/.hermes/config.yaml`) succeeded with `HTTP 200`.

### Command used to launch Mercury with Command Code Go
```bash
MERCURY_BASE_URL="http://127.0.0.1:8788/v1" \
MERCURY_MODEL="deepseek/deepseek-v4-flash" \
MERCURY_API_KEY="dummy" \
MERCURY_GATEWAY_SERVER_TOKEN="mercury-mobile-test-token-20261215-abcdef123456" \
/tmp/mercury-official-build/extracted/Mercury.app/Contents/MacOS/mercury gateway \
  --host 127.0.0.1 --port 8765 --data-dir /tmp/mercury-mobile-test-profile
```

---

## 2. What Worked End-to-End

| Flow | Result | Notes |
|---|---|---|
| Gateway startup & health | **Pass** | `GET /health` → `200 OK` (`version: 0.3.1`, `state: ready`) |
| Discovery & profiles | **Pass** | `GET /api/status` → `200`; `GET /api/profiles` → `200`; `POST /api/auth/ws-ticket` → `200` |
| App connection (`Token` auth) | **Pass** | `Mercury-Local` showed green dot `Signed in`; `Agents` count increased `3 → 4`; `Hermes` appeared with `DeepSeek V4 Flash` |
| New Session creation | **Pass** | Tapping `+` (**New Session**) → `Hermes` opened the `New Session` composer cleanly |
| Turn 1 streaming chat | **Pass** | Prompt `"Say hello from Mercury in 5 words"` streamed `"Hello from Mercury, your agent."` via Command Code Go |
| Multi-turn context | **Pass** | Follow-up `"What did I just ask you?"` answered `"You asked me to say hello from Mercury in five words."` |
| Session persistence (server-side) | **Pass** | `GET /api/sessions`, `/api/profiles/sessions`, and `/api/profiles/sessions/sidebar` all recorded `chat-18f136c7f8b4f090-959b-0` (`message_count: 4`) |

---

## 3. Errors & Parity Gaps Found on Hermes Mobile × Mercury

| # | Screen / Action | Exact Error Observed | Underlying Cause / Endpoint |
|---|---|---|---|
| 1 | **Chat history refresh** (after every turn) | `Couldn't refresh history: Could not read response: Missing api_content.` | `GET /api/sessions/{session_id}/messages` returns `content` and `text` on each message object, but omits `api_content` (confirmed `api_content` is absent across `crates/gateway/src/`). |
| 2 | **Typing `/` slash command** (e.g. `/status`) | `Cannot decode commands.catalog result: Expected mf8, but had ie8 as the serialized body of kotlin.collections.LinkedHashMap at path: $.skills` | `commands.catalog` in `crates/gateway/src/slash_commands.rs` returns `"skills": []` (JSON array), whereas Hermes Mobile expects a JSON object/map (`{}`) at `$.skills`. Also prevented submitting `/status` while the command-suggestions popup showed an error. |
| 3 | **Tapping `Hermes` directly under Agents on Home** | `A native session is required` (with `Retry`) | `crates/gateway/src/methods/dispatch.rs` (`profile_method`, line 341) rejects every RPC method except `onboarding.state`, `setup.runtime_check`, and `setup.status` with `A native session is required` when `!peer.canonical` (legacy WS connection). Also, saved session `chat-18f136c7f8b4f090-959b-0` did not show up under `Hermes` on the Home screen even after pull-to-refresh. |
| 4 | **Agent → Skills** | `HTTP 404` | Mercury gateway has no REST `/api/skills*` route in `crates/gateway/src/lib.rs` (only RPC `skills.reload` / `skill.*`). |
| 5 | **Agent → Projects** | `Projects unavailable: Method not implemented by the Rust gateway: projects.tree` | `projects.list` / `projects.get` / `projects.create` exist in `rpc.discover`, but `projects.tree` is missing from `METHODS` in `crates/gateway/src/methods/dispatch.rs`. |
| 6 | **Agent → Providers** | `Providers Unavailable — The providers could not be loaded.` | Mobile provider listing endpoint/RPC is missing or incompatible on Mercury `v0.3.1-main.1581`. |
| 7 | **Agent → Plugins** | `Plugins unavailable — This Hermes version does not support managing plugins from Hermes Agent. Update Hermes and try again.` | Mercury does not expose the Python gateway's plugin management REST/RPC contract expected by Hermes Mobile. |
| 8 | **Agent → Connections (Connected Accounts)** | `Update Hermes to connect accounts — This server does not support Connected Accounts.` | Connected Accounts server feature is not implemented in Mercury `v0.3.1-main.1581`. |
| 9 | **Agent → Connections → Device Access** | `PLUGIN: Not installed` (`hermes-mobile-app-connector`) | Mercury is a pure-Rust gateway and does not load Python plugin HTTP routes (`/api/plugins/hermes-mobile-app-connector/*`) needed for mobile pairing / device capabilities. |
| 10 | **Agent → MCP** | `MCP unavailable — This Hermes version does not support MCP management. Update Hermes and try again.` | Only `mcp.servers.list` / `reload.mcp` exist in `rpc.discover`; full MCP management UI endpoints expected by the app are absent. |
| 11 | **Agent → Routines** | `Routines unavailable — Routines could not be loaded.` | Routines listing/management contract expected by Hermes Mobile fails against Mercury (`cron.*` vs expected REST/RPC shape). |
| 12 | **Direct HTTP OpenAI adapter** (`POST /v1/chat/completions`) | `HTTP 404 Not Found` (on `v0.3.1-main.1581`) | Note: `openai::routes()` exists on your local `feat/b11-batch` branch (`crates/gateway/src/openai.rs`), not yet in the `v0.3.1-main.1581` release binary. |
| 13 | **Command Code Go model tier** (`claude-haiku-5-5`) | `HTTP 502` / `403 FORBIDDEN: MODEL_NOT_IN_PLAN` | Command Code Go plan excludes `claude-haiku-5-5` (requires GOAT+ or on-demand); use `deepseek/deepseek-v4-flash` instead. |

---

## 4. Highest-Impact Fixes for Hermes Mobile Compatibility

If targeting **Mercury × Hermes Mobile** compatibility first, fixing the top 3 items unblocks the core chat experience:
1. **Add `api_content` to `GET /api/sessions/{session_id}/messages`** (in `crates/gateway/src/rest.rs`) so history refresh and reopening chats work without `"Missing api_content."`.
2. **Change `"skills": []` → `"skills": {}` in `commands.catalog`** (in `crates/gateway/src/slash_commands.rs`) so `/` slash-command autocomplete decodes without crashing.
3. **Implement `projects.tree`** (in `crates/gateway/src/methods/dispatch.rs`) and check why tapping the `Hermes` agent row on Home sends a non-canonical (`!peer.canonical`) call that triggers `"A native session is required"`.
