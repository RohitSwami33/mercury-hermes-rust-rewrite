# OpenAI-compatible Chat Completions

Follow the [single-profile startup instructions](../../gateway/README.md#optional-inbound-chat-completions). The default gateway build excludes this plugin. A feature-enabled listener without the flag also leaves the routes unmounted.

Use a profile owner bearer token over the same protected transport as the gateway. `GET /v1/models` lists the configured model and `GET /v1/models/{model_id}` retrieves it. Send a JSON object with `messages` to `POST /v1/chat/completions`. The initial model must match the profile. Supply an `Idempotency-Key` when retrying a request and keep the payload unchanged.

Model discovery accepts IDs such as `vendor/model` with literal or URL-encoded slashes. Both model endpoints include `mercury_capabilities`, which describes the adapter’s protocol support independently of the underlying provider. Only text output is supported. A request for JSON mode or a JSON schema returns HTTP 400 before inference.

The response header `X-Hermes-Session-Id` identifies the saved conversation. Return it with a new user message to continue. A continuation uses the saved session model even after the profile switches models. Omitting the model selects the saved one. A conflicting name returns 404 before inference. Consecutive user messages, including a final group, form a single prompt separated by blank lines.

Retries using only the idempotency key restore the original session model before validation. A changed prompt returns 409 without rewriting settings or history. Both continuation paths require gateway-issued ownership metadata. Native sessions labeled `api` and unmarked sessions from earlier development builds cannot be resumed through the adapter.

Send each session and idempotency header at most once. Omit the session header to start a chat. An empty session header returns HTTP 400. The adapter accepts an omitted or null `n` as one completion. It rejects legacy `functions` and `function_call` requests and history before contacting the provider.

A new chat saves the provider group with its named endpoint. Reopening that chat retains the original group after a profile change. Without a saved endpoint binding, the gateway resolves the group from the current profile when opening the session.

System instructions become part of the stored prompt. User images must be supported base64 data URLs. The server uses profile generation settings and ignores client sampling overrides. This first implementation rejects streaming, tool history and client-supplied tools. It does not implement the Responses API.

Run `cargo test --locked -p mercury-openai-plugin` for parsing and real HTTP integration tests with an isolated provider. Run `cargo test --locked -p mercury-gateway-core --lib capture_images_refuses_over_cap_sets` for attachment staging.
