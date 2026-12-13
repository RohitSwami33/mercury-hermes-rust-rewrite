# CLIProxyAPI stock plugin parity specification

The parity reference is the Python `cliproxyapi-provider` and its `cpa-status` companion at v0.9.0, commit `3db89b2f4529179f92c434401093cb246e6febe5`, for Hermes 0.23.2 and later. Mercury uses the stock Rust provider crate and the separate launcher crate for its gateway and desktop entry points. [Python provider contract] · [Python status contract] · [Mercury setup]

## Problem and outcome

Mercury users need to bring over their CPA configuration and confirm that model selection, inference, billing, and account checks use the intended pool and credentials. A migrated profile needs to start from its warm catalog and keep saved sessions usable. Operators need health and quota in the native owner and supported messaging channels. Mercury builds can omit the stock plugin.

## Current parity inventory

The [local acceptance results](#local-acceptance-results) record a historical provider baseline. Current Rust fixtures cover the registered provider, synthetic accounts and loopback services. Signed-in vendor accounts and billing attribution remain [open acceptance checks](#open-plugin-acceptance). The [host checks](#mercury-release-and-gateway-acceptance) cover live messaging and the packaged macOS picker separately.

| Capability | Implementation in the current worktree | Local evidence |
| --- | --- | --- |
| Profile import and model selection | `configuration.rs` projects local and named pools, custom groups, defaults, and credentials into Mercury's endpoint registry. Native and channel pickers carry the endpoint and group separately. | Fixtures verify explicit URL and wire selection, name collisions, missing keys, and saved route identity. [Configuration] · [Gateway fixtures] · [Inference fixtures] · [Telegram fixtures] |
| Discovery, grouping, and startup catalog | `catalog.rs`, `management.rs`, and `persisted.rs` combine the public and authorized catalogs, memoize refreshes, and reload matching snapshots on startup. | Fixtures verify empty success, stale reuse, expiry, binding changes, and inference while management is pending. [Catalog fixtures] · [Inference fixtures] |
| Per-model APIs and metadata | The provider projects public, management, external, and explicit metadata and resolves the Chat Completions, Messages, or Responses wire per route. Mercury's existing request builders handle the selected wire and reasoning. | Fixtures verify grouping, metadata precedence, explicit effort and off, and encrypted Responses reasoning through tools and session reopen. [Plugin entry] · [Catalog fixtures] · [Inference fixtures] |
| Billing and fallback | The plugin resolves source, management, default billing, and group billing credentials. Mercury's existing fallback chain consumes the routed endpoint and group. | Fixtures verify billing list isolation and direct, scheduled, channel, and delegated fallbacks. A real billing gateway still needs qualification. [Catalog fixtures] · [Inference fixtures] |
| `/cpa` account health | `command.rs` and `status.rs` report pool and account health, recorded quota, cooldown, renewal, version, and management errors. | Fixtures verify alias and account scope, safe diagnostics, shared key rejection, and zero vendor calls for health. [Command scope] · [Status fixtures] · [Gateway fixtures] |
| `/cpa quota` | `quota.rs` dispatches the six built-in adapter families and the CPA plugin quota family through the shared management and probe policy. | Rust fixtures and published CPA runs cover all seven families using synthetic accounts and a local dynamic quota plugin. [Quota requests] · [Quota decoding] · [Catalog fixtures] · [Status fixtures] |
| Operator and channel commands | The optional launcher crate registers `/cpa`. The gateway owns admission, authorization, reply routing, and formatting. | Loaded-plugin fixtures cover the native owner, Telegram, Discord, Slack, and both WhatsApp transports. [Gateway launcher] · [Desktop launcher] · [Gateway fixtures] · [Messaging fixtures] |
| Optional crate and packaging | The provider plugin depends on Mercury's engine; the launcher crate composes a host with the plugin and supplies the release binaries. The release scripts select those binaries. | The launcher is the only direct runtime consumer. The engine and desktop use the plugin in tests. Windows and Ubuntu packages loaded the plugin. The stock hosts built without it. [Plugin manifest] · [Windows package] · [Linux package] |

## Target architecture

The dependency direction stays **`mercury-cliproxyapi-launcher` → `mercury-cliproxyapi-plugin` → Mercury** and **`mercury-cliproxyapi-launcher` → Mercury's gateway and desktop**. The plugin registers through the existing engine `ProviderCatalog` seam and does not depend on either host. The launcher's optional gateway and desktop binaries compose the host and plugin. Core and sibling adapters keep the plugin out of normal and build dependencies. The [engine](../../engine/Cargo.toml) and [desktop](../../desktop/Cargo.toml) use it as a development dependency for integration tests. Keep the launchers as the composition entry points. [Plugin manifest] · [Gateway launcher] · [Desktop launcher] · [Engine provider seam]

| Ownership | Current seam | Target responsibility |
| --- | --- | --- |
| Stock plugin configuration | `src/configuration.rs`, provider `endpoints` and `credential_variables` | Parse Python-compatible CPA config into profile-local endpoint descriptions, defaults, credential bindings and safe diagnostics. |
| Discovery and routing | `src/lib.rs`, `src/catalog.rs`, `src/persisted.rs`, provider `cached`, `discover`, `route` and `identity` | Produce and persist the effective catalog. Resolve each model and group to a wire, capabilities and the selected credential scope. |
| Management and command behavior | `src/management.rs`, `src/storage.rs`, `src/command.rs`, `src/status.rs`, `src/quota.rs` and `src/quota/usage.rs` | Own CPA HTTP paths, caps, status decoding, aliases, probe orchestration, privacy rules and user-facing report content. |
| Mercury engine and profile owner | `Provider`, `EndpointStore`, `GenerationOptions`, `FallbackProvider`, native model and slash APIs | Keep saved endpoints, execution, fallback orchestration, session selection, and the validated transport host-owned. Use existing callback and configuration types. Add only the host data or callback needed for a requirement those types cannot express, such as a typed unavailable route or generic capability values. |
| Messaging adapters | Shared command admission and delivery, with platform-specific intake and rendering | Authenticate the operator, preserve room and thread scope, and render the plugin's report through the normal command reply. The adapters have no CPA HTTP, quota or credential logic. |

Provider state comes from the owning profile on each request or startup load. Pass validated purpose and credential scope into the engine at the existing seam. Keep CPA-specific import rules, account logic, and protocol policy in this crate. Preserve the existing engine's independent request builders and bounded HTTP transport. Reuse the shared model-list parser with explicit empty-list semantics appropriate to CPA. [Engine provider seam] · [Engine requests] · [Endpoint store] · [Gateway model choices]

## Configuration and credential routing

### Import and selection

Extend the existing config parser, with one parsed representation consumed by provider discovery, `/cpa`, and credential environment filtering. Resolve secrets through the owning profile's file and environment using the current Mercury precedence. Retain whether a key variable was declared separately from whether its value resolved. Record configuration errors against a validated pool, group, and field. An unusable pool remains diagnosable and valid siblings remain usable. Diagnostics may name validated variable names and suggest corrective fields. They must omit values, malformed raw config, credential URLs, and response bodies. [Configuration] · [Command scope] · [Endpoint store]

- Expose `cpa-local` when there are no named pools and the local base URL is valid. Give a missing `CPA_LOCAL_API_KEY` hint and leave Mercury's existing default alone until the local route is usable or explicitly selected. Accept `CPA_LOCAL_BASE_URL` with or without `/v1`. Invalid URLs produce a safe diagnostic and zero requests.
- Keep named source, management, billing and group configuration usable through the existing pickers and saved-endpoint APIs. Treat an omitted, null or blank group `api_mode` as automatic. Honor empty/null optional collections accepted by the Python parser. Distinguish invalid values from valid defaults and preserve case-sensitive shell-pattern membership.
- Resolve and validate `model.provider` and `model.default` together with explicit `model.api_mode` and `model.base_url`. An explicit selection that fails reports the fault before contacting any provider. A saved native profile or explicit per-session selection keeps its current precedence. For imports with a top-level URL override, use the validated effective URL for inference and, for an unbilled profile, the effective source root for discovery. Routed configuration retains its separate CPA source root. Root fields managed by the plugin normalize their API suffix once. The explicit legacy inference base retains its configured path, including an explicitly supplied `/v1`.
- Keep `cpa-<pool>` and `cpa-<pool>-<group>` stable when unambiguous. If a generated group ID collides with an endpoint ID or another generated group, never silently retarget the ambiguous name when a catalog refresh adds the group. Resolve through the owning endpoint and separate group identifier in the picker and native routes. Reject an ambiguous bare name with a safe disambiguation hint. Preserve prior selections by their stored endpoint and group identity.
- Continue to support refresh, session-only selection, and profile-default selection through native model options and `/model`. A group slug, URL, wire, or resolved key change must never turn an existing saved selection into a different credential scope without an explicit new selection. An unchanged selection reopens in the same scope. [Gateway model choices] · [Channel model picker] · [Gateway fixtures] · [Telegram fixtures]

### Billing credential rule

A routed pool has a source client credential, an optional CPA management credential, and a different billing credential for each effective route. The wide route uses the default billing binding. A group inherits that binding only when it declares no override. A declared but unset or invalid group key makes that group unready, even when the default key exists. A missing default billing key leaves groups with usable explicit keys available. Source discovery and management status remain accessible with their own valid credentials. [Configuration] · [Engine transport options] · [Engine requests]

Credential resolution for inference must finish before the first HTTP request. If the selected route cannot authenticate, return a diagnostic for that route. Never retry the same request with the default billing key, source client key, or management key. Mercury may still try a separate fallback explicitly configured by the operator under the existing fallback policy. For an imported authenticated route, an absent declared client key cannot turn into anonymous discovery or inference. Preserve any explicitly supported anonymous behavior of native endpoints. No client key goes to CPA management or a billing gateway. No billing key goes to the source. No management key goes to inference. [Engine requests] · [Native fallback] · [Catalog fixtures]

Billing lists remain keyed by validated billing root and exact resolved credential. Only retain the discovered IDs that the billing key lists, including an authoritative empty list. Before that key's first successful listing, use the source candidates for a usable route. On a transport, HTTP or payload failure reuse the last successful list for that same billing scope. An unready route never borrows another route's list. Preserve group-only models when the group can bill them and the wide route cannot. Source membership and metadata stay under CPA authority, including when a billing gateway translates the wire or fails over independently. [Public catalog and billing] · [Catalog fixtures]

## Catalog, wire, metadata, and fallback

### Startup, refresh, and storage

The normal startup path registers configured wide endpoints and projects any valid disk snapshot without network. With an empty cache the wide endpoint remains selectable. A successful listing publishes newly discovered groups during runtime. Preserve the 30-second public memo, explicit refresh, 15-minute management cadence, and bounded cold inference behavior. Normal inference may use the cached routing data or a bounded public read. It must never await a management pass. [Plugin entry] · [Persisted catalog] · [Management discovery]

- Treat a structurally valid successful empty source list as an authoritative catalog. Replace the in-memory and disk snapshots, remove old groups and routes, return empty model options, and keep the empty result on offline restart. A request failure or invalid payload retains a same-scope stale catalog and reports the refresh error. Keep the current behavior of non-CPA model providers.
- Borrow a source snapshot across pool rename, display/group override changes, and a new billing route only when the normalized source and client credential scope match. Recompute routes and billing filters under the new configuration. Treat a different resolved source or billing key as a new scope. Never borrow its model visibility offline from a different key.
- If the same previously resolved management binding is temporarily unreadable, preserve its last safe management-derived metadata and membership only for the matching source/client scope and identical declared profile binding. Store sufficient nonsecret provenance to distinguish that condition from removing the binding or resolving another key. Disable management requests while the value is unavailable. Prefer public data when the prior scope cannot be established. A rejection or rotation prevents reuse of that key's privileged results.
- Retain read compatibility for existing Mercury snapshot formats. Mercury owns its own store. A migration from Python config warms the native catalog from CPA. Legacy Python caches do not establish Mercury credential scope, and mixed Python/Mercury processes do not share a rejection lock. Document that boundary for operators moving a pool from Python. [Persisted catalog] · [Private storage] · [Management discovery]

### Wire and model metadata

Preserve the existing provider wire map. Claude, Kimi, and Kiro use Messages. Codex, xAI and Meta use Responses. Gemini, Vertex, AI Studio, Gemini Interactions, Antigravity, Devin, OpenAI-compatible and other executors use Chat Completions. Explicit selection or fallback wire overrides precede group overrides. The wide route uses known group membership and falls back to Chat for unlisted IDs or conflicting wire families. Custom pattern-only groups decide the wire when a known non-chat group name or explicit wire supplies it. Shared-ID membership can appear in multiple groups. Keep Mercury's namespaced Devin recognition and Responses encrypted reasoning replay through tool rounds and reopen. [Plugin entry] · [Engine requests] · [Catalog fixtures] · [Inference fixtures]

Discover models from the main valid CPA list. Keep public `owned_by` membership for models that the management provider mapping does not see. Apply group pattern overrides after the upstream group computation. Optional Grok-shell, Gemini and Anthropic public probes enrich only exact IDs from the main list, using existing name normalization and cloak matching. Keep the Anthropic 64,000 output sentinel unknown. Management definitions enrich matching IDs and precede public metadata. [Public catalog and billing] · [Management discovery] · [Catalog fixtures]

Import the reference's `providers.<name>.model_overrides` and configured `catalog_provider` for CPA profiles. Resolve each metadata field using explicit model override, then CPA management definition, then CPA public metadata, then the configured public catalog's record. Resolve named capabilities with the same precedence. Unknown fields stay unknown. Import is limited to the reference's supported model and capability field types, including context, max output, vision, reasoning and named efforts, PDF input, and structured output where published by the external catalog. Apply external metadata to existing IDs only. If no shared external catalog reader is available, implement the bounded, unauthenticated fallback inside this crate. A failure to enrich leaves CPA discovery usable. It must never gate routing or carry CPA credentials to the external catalog. [Python metadata contract] · [Engine model types] · [Public catalog and billing]

Apply `agent.reasoning_effort` to imported CPA routes when native request or profile settings have not supplied a value. Keep an explicit off choice and omit the field when unset. Clamp the requested effort to the nearest weaker supported wire level or the lowest supported level when none is weaker. Use the current engine request builders for Anthropic and Responses. The route limiter and picker use the same effective model metadata. [Engine requests] · [Engine model types] · [Inference fixtures]

### Fallback

Import CPA entries in `fallback_providers` and `delegation.fallback_providers` through the existing endpoint/group and `FallbackProvider` representation. Keep order, explicit wire and validated per-entry URL, and the distinction between omitted delegated settings and an explicit empty delegated chain. An explicit native profile chain wins, including an explicit empty chain. Invalid CPA entries produce safe diagnostics and leave other valid routes usable. The importer handles CPA entries in the profile, while Mercury's existing settings continue to own unrelated providers. Do not run a second retry chain inside the plugin. [Native fallback] · [Native profile settings] · [Inference selection]

Retain the host's direct, scheduled, channel and delegated fallback entry points. Route an allowed retry with the fallback endpoint's group, model, wire and credential. Preserve completed tool work and subsequent primary selection as in the existing tests. When a delegated chain is omitted, inherit the normal chain. When a declared chain is empty, use no fallback for the delegated turn. [Native fallback] · [Inference fixtures] · [Engine delegation]


## Management and account health

Discovery uses only CPA's credentials, credential-model and model-definition reads. Keep v8 credentials with v0 `auth-files` fallback on 404, at most three sampled accounts per provider, 32 HTTP calls and 20 seconds per pass. Read built-in definitions before plugin definitions. Preserve public-only fallback, stale management data after transient errors in the same scope, and empty or unsupported definition handling. Source and billing discovery use the bounded direct client, no redirects or environment proxy, and the established HTTPS/private-address HTTP policy. Preserve CPA's Grok-shell and Anthropic metadata request markers. [Management discovery] · [Public catalog and billing] · [Engine transport options]

Coordinate discovery, health and quota through the existing root lock and salted rejection record. Catalog refresh skips a busy lock and retains its next opportunity to refresh. Operator commands can wait up to 25 seconds. An outer 401 latches the rejected key before releasing the lock and stops new management traffic using it, including after restart. An outer 403 is an unavailable or forbidden operation. An inner 401 is a vendor account failure. Preserve a bounded latch history and rotation recovery. Keep full admin credentials, auth indices, project IDs, raw account records and vendor bodies out of persisted catalog and report text. Terminal and cron handling continues to exclude imported credential variables, including names for any incomplete but safely parsed binding. [Management discovery] · [Private storage] · [Shell environment] · [Cron environment]

### Command selection and diagnostics

Use the existing native `/cpa` handler and endpoint store. Scope health to overview, pool or provider. Live quota requires a pool, with optional provider or `plugin`. Bare quota and help perform zero HTTP requests. Normalize typed known provider aliases with the same mapping the account listing uses, including `grok` and `x-ai`, `kimi-ai` and the known Kimi domain names, and `muse`. Validate ordinary selectors separately from the explicit alias list. Preserve endpoint selection independently of provider normalization. Unknown pool or provider output includes validated alternatives when available. A provider-only live argument supplies a usage hint when it names no configured pool. No vendor probes run for an unknown provider. [Command scope] · [Health reporting] · [Python status contract]

Distinguish public-only setup, unset declared management variable, invalid configuration, rejected key, disabled remote management, unsupported route, and unavailable CPA. Deduplicate requests by root and management credential. Show a keyless alias under the same CPA owner with a hint to the authorized pool. Different administrator credentials on the same CPA remain independent. Preserve the command-only 20-second listing cache. Check the shared rejection record for the proxy and key before returning cached health or quota. [Command scope] · [Health reporting] · [Gateway fixtures]

### Health output

Show state, cooldown or exhaustion, and recent and cumulative request data at the appropriate summary or detail level. Credential-level cooldown uses the governing future timestamp. The health summary includes earliest retry, earliest known free time, and counts requiring sign-in when CPA provides that information. At account level distinguish a still-serving token, a token that remains valid during cooldown, an expired token and an unknown expiry. Favor an actionable explanation for known vendor messages, including a Cognition renewal error. For safe free-text diagnostics use a bounded masking projection of permitted fields. Suppress URLs, addresses, filesystem paths, emails, project identifiers, authorization text, control characters and known secret strings. Use a category when text cannot be safely rendered. Keep stable, masked labels usable for distinguishing rows. Localized wording and anonymous identifiers can differ from Python. [Health reporting] · [Python status contract]

Report last-hour success/failure totals from the recent 10-minute buckets, CPA cumulative counts and per-account priority when available. Keep ordinary `/cpa` free of vendor quota requests. Report Claude and Codex recorded 5-hour/weekly and Devin recorded day/week quota, observed age, and meaningful reset and exhausted states. An absent record does not establish capacity. A zero Devin signal without a reset is unknown. Display a validated current version from the listing header. For a plain overview with a valid current version, use CPA's guarded latest-version route and 404-only v0 fallback. Memoize success for six hours and failure for ten minutes. Accept reference-compatible two-, three-, and four-component version forms. Compare the numeric release components using the reference precedence. [Health reporting] · [Quota decoding] · [Python status contract]

## Live quota

Keep a single bounded runner and the current vendor adapters. After the guarded listing, serialize the first actual vendor or plugin probe until a response proves management authorization for the quota work. Keep a maximum of four in flight, up to 20 accounts per run, at most four logical vendor probes per account, and no new vendor probe after the 60-second deadline. Mark deferred work as unchecked, skip disabled accounts, and keep completed scoped results for 60 seconds. Repeats use the same root/key/selector partition. Account or target IDs never appear in rendered output or on disk. [Health reporting] · [Quota requests] · [Python quota contract]

Separate run-level outcomes from account outcomes. The runner negotiates v8 `requests/api-call` with one v0 fallback on 404. When both are missing, stop the unsupported API-call pass and report that CPA lacks live API-call support. Do not retry it for later accounts, and do not turn the route error into a page of rejected accounts. Explicit plugin-only quotas continue to use their separate v8 capability. A later outer 401 stops dispatch and persists the key rejection. Preserve actionable diagnostics for rejected vendor token, missing index or project, absent quota data, blocked or unavailable service, and pending work. A successful primary usage result survives a nonfatal optional tier lookup failure. [Quota requests] · [Health reporting] · [Python quota contract]

Devin live quota requires the request-body token substitution introduced in CLIProxyAPI v7.3.2. When CPA reports the published v7.3.0 or v7.3.1 release, mark Devin unchecked with the version requirement before sending any Devin quota request. Continue checking other providers selected in the same pool. [CPA body token substitution]

Render finite used percentages consistently with the out decision. A used value below 100 must never display as 100. Show a future reset at the reference threshold of 80% or when the pending-meter state has a known reset. Keep account-wide exhaustion separate from scoped feature/group limits. Order usable accounts by the most restrictive applicable window, Antigravity accounts by the most open group, exhausted accounts by next free time, then failures and unchecked rows. Use a stable masked-label tie-breaker. Preserve bounded output with complete rows and an omission hint. Mercury can retain its timestamp and layout conventions while retaining the age, window, reset, tier and availability meanings. [Health reporting] · [Quota decoding] · [Python quota contract]

| Adapter | Request and output contract | Required verification |
| --- | --- | --- |
| Claude | OAuth usage and the optional post-usage profile read, with the reference headers. 5h/week, scoped model and app limits, extra spend/limit, credit pools and allowlisted plan tiers. | Exercise credit and scoped-plan cases through the existing fixture. A full scoped window leaves other models available. Tier failure preserves usage. |
| Codex | WHAM usage with optional validated account ID. Duration-based windows and reset forms, scoped additional limits, credits and banked reset count. Read subscription expiry from the listing claim. | Count up to four distinct usable additional limits after skipping blank or duplicate entries. Without a usable or pending meter, report no quota data, even if the reply only carries plan or blocked state. Cover relative reset and an expired subscription date. |
| xAI/Grok | Two billing GETs with the fixed client headers. Weekly/pending credits, monthly spend when limited, products, PAYG and prepaid. | Both request shapes and a usable result after a vendor-level failure remain covered. The `grok` selector reaches the same account scope as `xai`. Keep the Responses inference wire and encrypted items. |
| Antigravity | Up to three fixed quota hosts on eligible vendor or data failure, followed by one `loadCodeAssist` tier read. Per-group windows and safe plan. | Treat exhaustion as account-wide only when all groups are out. Surface partial scopes and group resets. Keep management denial separate from vendor fallback. |
| Devin/Cognition | Fixed chisel `GetUserStatus` envelope using CPA's token substitution. Daily and weekly remaining-to-used conversion, resets, and safe plan. | A plan-only response is no data. 99.6% used displays below 100%. A truly full window shows out and preserves reset. Health retains a safe renewal explanation and recorded window age. |
| Kimi | Fixed `.com` or `.ai` usage endpoint selected from validated listing information. Report limit windows, week, month and resets. | Missing or unknown unit defaults to minutes. Use seconds for a seconds-based duration that is not a whole minute. Cover 120 implicit minutes as 2h, 30s as 30s, both service domains, and weekly/monthly limits. |
| CPA plugin quota, including Kiro | Validated `supports_quota` metadata and v8 quota GET with the checked plugin ID and account index. Plugin meters and safe plan. | Kiro and a generic qualifying plugin keep the plugin-only selector. Disabled entities and unsafe IDs send no requests. An unsupported plugin feature leaves the rest of the pool usable. |

Keep the existing closed vendor probe allowlist. Preserve existing exact methods, fixed hosts, headers, token placement, optional validated request fields, reply caps, and no-redirect behavior. CPA fills the token placeholder. The plugin never needs a raw credential download, a paid xAI probe, a reset, a subscription action, or a management write. Meta remains available for model routing and recorded health. Meta live quota, aggregate plugin quota, unidentifiable Kimi `.ai` logins, and upstream unreleased features stay outside the v0.9.0 contract. [Quota requests] · [Quota decoding] · [Python quota contract]

## Host and packaging integration

Use the launcher crate to enable the provider and command. Native releases and gateway processes continue to use the existing package and owner entry points. Add a profile-local `cliproxyapi.status_enabled` boolean that defaults to true for an existing stock-plugin launch. A false value disables `/cpa` independently of provider discovery and inference. Missing or disabled command capability hides it where the host supplies command discovery and fails safely if invoked through a channel manifest. The activation setting belongs to the plugin profile. Mercury does not need a second crate or Python install manager to represent the companion. [Plugin manifest] · [Native slash dispatch] · [Mercury setup]

Keep the gateway as the owner of operator authorization, admission, dispatch, durable reply and adapter formatting. For an active conversation, use the host's command admission to return an explicit busy result before issuing any CPA request. Keep management command arguments out of model turns. An operator action for a separate idle conversation can still proceed. Authorization and destination scope must hold at command execution and reply. Report details only to the authorized requester or permitted source room and thread. Where supported, use the existing gateway code-block formatter for platform-aligned quota output and keep adapter limits. [Channel command dispatch] · [Gateway report formatter]

- **Native owner and packaged desktop.** Keep model selection and `/cpa` discoverable and functional with the plugin launchers. The stock host compiles, launches and offers its existing providers without the plugin installed.
- **Telegram, Discord, Slack and WhatsApp.** Run health and scoped quota against a loaded plugin using each stock adapter. Preserve Telegram/WhatsApp source conversation and thread scope and Discord/Slack requester-only slash presentation. Keep Slack's native slash and text entry paths and the existing distinction in their visibility. Test unauthorized, duplicate and busy input through the gateway. Preserve zero vendor calls on health and on denied command requests.

CLIProxyAPI messaging parity is evaluated through the shared gateway command interface and the stock adapters listed above. Matrix and Mattermost transport readiness is tracked in the gateway's adapter specs. Their adapters can use the shared command interface when implemented. [Gateway adapter contract] · [Matrix adapter spec] · [Mattermost adapter spec]

The stock gateway and desktop remain independently buildable with all optional paths checked for reverse dependencies. Package scripts may choose the launcher binaries without adding an edge from either host to the plugin. [Plugin manifest] · [Gateway launcher] · [Desktop launcher]

### Mercury release and gateway acceptance

The release workflow launches the packaged desktop on Windows, Linux and macOS. A window smoke test alone leaves the following interactions unverified. [Package workflow] · [Windows package] · [Linux package] · [macOS package]

| Host check | Prerequisite | Pass condition |
| --- | --- | --- |
| Stock messaging delivery | Authorized operators and reply destinations on Telegram, Discord, Slack, and WhatsApp. | Run health and scoped quota through each stock adapter and verify thread or conversation scope, requester-only delivery where applicable, and operator admission. [Channel command dispatch] · [Messaging fixtures] |
| macOS release | A macOS release runner. | Build and launch the packaged desktop through the release workflow and check the plugin-backed owner model picker and `/cpa`. [Package workflow] · [macOS package] |

## Migration and compatibility

This is a compatibility-preserving extension of the stock Rust crate. The external inputs are existing Mercury saved endpoints, session selections and native settings, plus the supported CPA subset of the Python YAML. Both sources resolve into the same endpoint, model routing, fallback and command paths. Keep the YAML projection in memory and leave native profile files under their existing owner. Keep persisted data readable across the change. If an added cache field needs a schema change, version and read it in the current storage module and use a single writer for the current format. Legacy input translation stays at import. The Python process and its cache files are outside the Rust runtime. [Configuration] · [Persisted catalog] · [Native profile settings]

## Testing decisions

Extend the crate's production-facing tests. Check report content by meaning, including relevant diagnoses, meters, ordering and omitted secrets. For behavior that changes state or contacts a service, assert observable outputs **and** request path, selected credential scope, request count or disk state as appropriate. Use disposable Mercury profiles and loopback fixtures. The existing tests cover native provider routing, selection, persistence, fallback, and quota. The reported audit regressions are baseline Windows reproductions, with 653 passing workspace tests and 27 ignored. The Python reference had five Windows failures in its file-mode and rejection-lock assertions. Keep those reference-host failures distinct from Rust behavioral acceptance. [Catalog fixtures] · [Gateway fixtures] · [Inference fixtures] · [Telegram fixtures]

| Verification surface | Required cases |
| --- | --- |
| Import and route selection through `model.options`, provider change and new/reopened sessions | Local no-key hint, named unset-key/invalid-field diagnostics, valid blank mode, explicit URL/mode, name collision, scoped defaults, two owning profiles, no default-provider substitution after a failed explicit CPA selection. |
| Inference and billing through the existing turn fixtures | No cross-key requests. Explicit group key missing with valid default, and inverse case with usable group. Test direct and billed route roots, empty and failed billing lists, group-only models, held selections and saved config round-trip. Preserve all three wires, management multi-membership and xAI encrypted reasoning replay. |
| Catalog and restart through the existing local HTTP fixture | Cold startup performs no management/discovery traffic before use. Empty success clears catalog and reloads as empty offline. Failure retains last success for the same key. Exercise explicit refresh, TTL, grouping rename, route addition, client rotation, management binding unreadable/removed/replaced, and late refresh publication. |
| Metadata and reasoning through catalog + inference together | Exact listed IDs only, management/public/explicit/external precedence, unknown and sentinel fields, no external catalog request with CPA credentials, external lookup failure, inherited effort and explicit off. Verify the picker and request builder use the same effective model capabilities and output ceiling. |
| Fallback through normal, delegated, scheduled and channel turns | Ordered explicit routes use the correct scoped key and wire after an eligible failure. Test missing versus empty delegated chain and selection of an imported billed group. Keep completed tools and later primary recovery. |
| Management coordination and privacy | Existing v0/v8 cases plus contention, restart with a rejected key, rotation, 403, duplicate root aliases, independent management keys, and truncated or oversized payloads. Assert secret filtering in terminal and cron for both complete and incomplete config. Ensure persisted fixture content contains no raw key or account identifiers. |
| `/cpa` gateway and stock Telegram fixtures | All scopes, aliases and suggestions. No vendor request for health or help. Safe subscription and cooldown diagnostics, valid token during cooldown, sign-in counts, next retry/free time, recorded quota age, status expiry, and malformed version/header handling. Include maliciously shaped display fields and assert output masks sensitive values across destinations. |
| `/cpa quota` fixture across every adapter | Single initial probe and per-root lock, v8/v0 dual 404 stops the API pass after the two requests, auth outer/inner split, bounded schedules, distinct scopes, and expired cache. Exercise the table's provider cases, including Devin no-data/near-full, Kimi minutes/seconds and domains, Codex late or duplicate scoped limits, and Antigravity partial exhaustion. |
| Adapter conformance and plugin launchers | Loaded-plugin health and scoped quota from each implemented adapter, command enabled/disabled, authorized/private delivery, busy conversation, denial and replay. Both plugin launchers start, and the stock gateway and desktop build independently. |

Use the plugin's existing `src/tests.rs`, owner and gateway tests, `tests/turn.rs`, and `tests/stock_telegram.rs` before adding a seam. Use integration tests at the existing owner and transport boundaries for host behavior. The narrow command and route callbacks remain the test surface for the finished architecture. [Catalog fixtures] · [Gateway fixtures] · [Inference fixtures] · [Telegram fixtures] · [Gateway adapter contract]

## Plugin completion gates

1. Pass the production-path fixtures using the workspace's runtime prerequisites. The targeted Rust check is `cargo test --locked -p mercury-cliproxyapi-plugin`. Follow it with `cargo check --locked -p mercury-cliproxyapi-launcher --features gateway,desktop` and `cargo test --locked --workspace --features mercury-cliproxyapi-launcher/gateway,mercury-cliproxyapi-launcher/desktop`.
2. Run `cargo check --locked -p mercury-gateway -p mercury-desktop` and `cargo tree -i mercury-cliproxyapi-plugin --workspace --locked --all-features --edges normal,build`. The launcher should be the only direct dependent. Include `dev` to see the engine and desktop test dependencies. Exercise both launcher binaries and verify the standalone stock gateway starts. [Plugin manifest] · [Gateway launcher] · [Desktop launcher]
3. Record supported CPA release compatibility separately from mocks. Cover public grouping (4.1.1+), legacy health (5.0.0+), version and update hints (6.3.36+ and 6.5.42+), built-in live quota (management API from 6.6.63+, Devin from 7.3.2+), management grouping (6.7.26+), recorded quota (reference floors 7.2.142+, Devin 7.3.0+), the v8 route family (8.0.0+), plugin quota (8.0.25+) and plugin definitions (8.0.34+). Exercise a legacy v0 deployment and a current qualified v8 release. Record which optional fields each published binary supplies. [Python release compatibility] · [CPA body token substitution]
4. Complete the live CPA account and billing scenarios below. Record the CPA version, scenario, and outcome with account secrets omitted.

### Open plugin acceptance

| Scenario | Prerequisite | Pass condition |
| --- | --- | --- |
| Cognition | A signed-in Cognition account in CPA v7.3.2 or later. | Discover and select a Devin model. Complete an inference, read account health, and confirm live daily and weekly quota for the same pool. |
| Other signed-in vendors and CPA quota plugins | Authorized profiles for Claude, Codex, xAI, Antigravity, Kimi `.com` and `.ai`, and a quota-capable plugin such as Kiro. Also use supported Gemini-family and Meta deployments for inference-only routes. | Select a model, confirm inference and account health, and confirm the quota windows and scopes the deployment supplies for quota-capable providers. |
| Billing gateway | A live billing gateway with an authorized CPA source and distinct default and group billing credentials. | Verify visible models and route selection for the wide and group scopes, then confirm inference is attributed to the selected billing credential. |

### Local acceptance results

The stock-crate baseline in `feat/cliproxyapi-provider` over `2e0b25e` passed 686 workspace tests on Windows with 27 ignored and 694 tests on Ubuntu 24.04 with 26 ignored. All 50 targeted plugin tests passed on each platform. The loaded-plugin suites exercised the owner, Telegram, Discord, Slack, WhatsApp Cloud and WhatsApp Linked command paths through local fixtures. After an intermittent Ubuntu timeout, the Telegram gateway fixture waits for the mock transport to send both replies before checking their durable records. The gateway fixture passed on both platforms. The standalone gateway and desktop built and launched with the plugin omitted.

The Windows packager produced the portable ZIP and an unsigned installer. The installer passed integrity validation, and all 3,641 application files in each package matched the release staging directory. The desktop opened a responsive window from the installer payload. The gateway role served the plugin, and the Python worker loaded the bundled runtime from both packages. Both payloads reported the Devin version requirement and sent zero quota probes against a v7.3.1 management fixture. The ZIP contained all five locked dependency notices.

An Ubuntu 24.04 guest built the Linux tarball and installed the Debian package. The tarball passed the release workflow's graphical smoke test under Xvfb and contained all seven required notices. The installed launcher served the model picker and scoped `/cpa` health through its gateway role. The installed Python worker loaded the bundled runtime.

The previous Windows installer payload reproduced a stale `/cpa` report after catalog discovery recorded a management-key rejection. The rebuilt Windows installer and ZIP payloads and the installed Ubuntu package reported the key rejection for both health and live quota without making further management requests. Public model discovery continued to work in the fixture.

| CPA evidence | Coverage |
| --- | --- |
| Released v7.3.0 and v8.0.51 Windows binaries | Public catalog and Mercury-routed inference to a loopback OpenAI-compatible upstream. |
| Released v6.6.63, v6.7.26, v7.2.142, v7.3.0, v8.0.0, v8.0.25, v8.0.34 and v8.1.10 Windows binaries | Mercury read public models, displayed the current version and a synthetic Claude account's health, and used the appropriate latest-version route. CPA's authorized API call substituted the synthetic token into a loopback request. Mercury sampled credential models and built-in definitions on versions that support them. The v6.6.63 and v8.0.34 overviews displayed a real update hint from CPA's public release lookup. |
| Dynamic plugin on v8.0.25, v8.0.34 and v8.1.10 | Mercury used the quota plugin ID from the credential listing and displayed the local plugin's quota. The v8.0.34 and v8.1.10 runs verified the plugin's model definitions. |
| Recorded Claude quota on v7.2.142 | A synthetic OAuth inference response supplied 5-hour and weekly quota headers. The released CPA binary saved both signals and their observation time in the v0 account listing. |
| Live Claude quota on v6.6.63 | The installed Mercury package reported both windows and the plan tier. The published CPA binary substituted a synthetic account token into both read-only requests to the loopback TLS fixture. |
| Live Codex, xAI, Antigravity, and Kimi quota on v8.1.10 | The installed Mercury package used the published CPA binary with only loopback networking. The fixtures verified Codex account ID forwarding and quota windows, both xAI billing reads, Antigravity's fallback host, tier and per-group exhaustion, and Kimi `.com` and `.ai` domain selection with distinct synthetic account tokens. Ordinary health sent zero vendor quota requests, and repeated quota commands used the cache. |
| Recorded Devin quota | v8.1.10 exposed both recorded windows after a synthetic, loopback account refresh. Mercury displayed the daily and weekly usage with their observation age. The v7.3.0 CLI sign-in and refresh each received both windows from the fixture. Its account listing omitted those signals after startup. Mercury displayed the available health information. |
| Devin inference and live quota | The installed Mercury package selected `devin/swe-2`, streamed a reply through the published Devin executor, and read account health on v7.3.0, v7.3.1, v7.3.2, and v8.1.10. The first two releases forwarded the body placeholder literally in the baseline run. The rebuilt package gave the version requirement and sent zero Devin quota requests on those releases. v7.3.2 and v8.1.10 substituted the synthetic token into the live query, and Mercury displayed and cached both quota windows. The servers ran with loopback as their only network interface. |
| Earlier minimum versions | The released Linux binaries ran in a network-restricted Alpine guest. Mercury grouped public models from v4.1.1 and ran inference through it. v5.0.0 supplied a providerless account listing, which Mercury reported under Other. v6.3.36 and v6.5.42 supplied account health and version headers. The v6.5.42 overview also displayed a real public update hint. |
| Vendor and billing fixtures | The seven quota adapter families, recorded Claude and Codex quota, and billed route selection passed local tests. |

## Compatibility boundaries

Use Mercury's native install, launcher, profile, and release mechanisms for capabilities that Python exposes through its separate provider and companion packages. The equivalents are native activation, endpoint management and command enablement. Python catalog pins, doctor output, a separate Python worker and its file or process formats are outside this spec. Mercury may keep stricter credential isolation, anonymous labels, local timestamp formatting, native operator authorization, and platform-specific presentation when they preserve the underlying functionality. Record those differences in setup and migration notes alongside the completed implementation. [Python provider contract] · [Mercury setup]

Cross-key cache borrowing and mixed-runtime lock interoperability remain deliberate boundaries. These boundaries and outstanding live checks must be visible when claiming parity. Vendor OAuth, account rotation and selection stay in CLIProxyAPI. This spec adds no account login flow, CLIProxyAPI write endpoint, generic messaging adapter, or fallback engine.

[Python provider contract]: https://github.com/duu261/hermes-cliproxyapi-provider/blob/3db89b2f4529179f92c434401093cb246e6febe5/README.md
[Python status contract]: https://github.com/duu261/hermes-cliproxyapi-provider/blob/3db89b2f4529179f92c434401093cb246e6febe5/cpa-status/README.md
[Python metadata contract]: https://github.com/duu261/hermes-cliproxyapi-provider/blob/3db89b2f4529179f92c434401093cb246e6febe5/README.md#metadata
[Python quota contract]: https://github.com/duu261/hermes-cliproxyapi-provider/blob/3db89b2f4529179f92c434401093cb246e6febe5/cpa-status/quota.py
[Python release compatibility]: https://github.com/duu261/hermes-cliproxyapi-provider/blob/3db89b2f4529179f92c434401093cb246e6febe5/README.md#cpa-versions
[CPA body token substitution]: https://github.com/router-for-me/CLIProxyAPI/commit/0719520f2aeddda2853dd1dde09ba28d9abde8c5
[Mercury setup]: ../../../README.md#cliproxyapi
[Plugin manifest]: Cargo.toml
[Gateway launcher]: ../cliproxyapi-launcher/src/bin/gateway.rs
[Desktop launcher]: ../cliproxyapi-launcher/src/bin/desktop.rs
[Engine provider seam]: ../../engine/src/models/cliproxyapi.rs
[Engine requests]: ../../engine/src/provider.rs
[Engine transport options]: ../../engine/src/cliproxyapi.rs
[Engine model types]: ../../engine/src/models.rs
[Engine delegation]: ../../engine/src/lib.rs
[Endpoint store]: ../../engine/src/credentials.rs
[Native fallback]: ../../engine/src/fallback.rs
[Native profile settings]: ../../engine/src/settings.rs
[Inference selection]: ../../engine/src/inference.rs
[Gateway model choices]: ../../gateway/src/provider_catalog.rs
[Channel model picker]: ../../gateway/src/messaging/channel_models.rs
[Native slash dispatch]: ../../gateway/src/slash_commands.rs
[Channel command dispatch]: ../../gateway/src/messaging/sessions.rs
[Gateway report formatter]: ../../gateway/src/messaging/commands.rs
[Matrix adapter spec]: ../../gateway/MATRIX_ADAPTER_SPEC.md
[Mattermost adapter spec]: ../../gateway/MATTERMOST_ADAPTER_SPEC.md
[Gateway adapter contract]: ../../gateway/ADAPTER_CONTRACT.md
[Shell environment]: ../../engine/src/shell/environment.rs
[Cron environment]: ../../engine/src/cron/script.rs
[Configuration]: src/configuration.rs
[Plugin entry]: src/lib.rs
[Persisted catalog]: src/persisted.rs
[Public catalog and billing]: src/catalog.rs
[Management discovery]: src/management.rs
[Private storage]: src/storage.rs
[Command scope]: src/command.rs
[Health reporting]: src/status.rs
[Quota requests]: src/quota.rs
[Quota decoding]: src/quota/usage.rs
[Catalog fixtures]: src/tests.rs
[Status fixtures]: src/status/tests.rs
[Gateway fixtures]: tests/gateway.rs
[Inference fixtures]: tests/turn.rs
[Telegram fixtures]: tests/stock_telegram.rs
[Messaging fixtures]: tests/messaging_cpa.rs
[Package workflow]: ../../../.github/workflows/build.yml
[Windows package]: ../../../scripts/package-windows.ps1
[Linux package]: ../../../scripts/package-linux.sh
[macOS package]: ../../../scripts/package-macos.sh
