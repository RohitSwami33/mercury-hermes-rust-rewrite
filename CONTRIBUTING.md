# Contributing to Mercury

When you send a message, the desktop shows the conversation, the gateway manages the active chat, and the engine runs the model and its tools. The session library gives the desktop and gateway a shared catalog of chats and projects. The gateway also handles messages from services such as Slack and Telegram.

## Run your first test

Start with stable Rust, Git, and the native compiler and linker for your platform. The [platform prerequisites](README.md#build-from-source) cover compiler setup and the additional tools for building the desktop app.

From the root of your checkout, run:

```sh
cargo test --locked -p mercury-library --lib tests::title_comes_from_first_prompt_and_user_rename_is_retained -- --exact
```

On the first run, Cargo may need network access to fetch the locked dependencies before compiling them. Look for `1 passed`. This test uses a temporary data directory and an example transcript, so you can run it before setting up a model account or starting the app. If Cargo reports `0 tests`, check the selector, including the `tests::` prefix. For a missing compiler or linker, check the platform prerequisites above.

To change how chat titles work, open the [title test](crates/library/src/tests.rs) and search for its name from the command. It checks that the title comes from the first prompt and that a manual rename survives later updates. The implementation is in [`Library::touch_session` and `Library::rename_session`](crates/library/src/lib.rs). Add your case to the test, rerun it, then run the session library suite:

```sh
cargo test --locked -p mercury-library
```

Looking for a first change? Issues labeled [good first issue](https://github.com/itsflownium/mercury-hermes-rust-rewrite/labels/good%20first%20issue) are small and self-contained.

## Find the code for your change

Use the [maintainer map](docs/maintainer-map.md) to go from a change to the owning code and its tests. [How a chat runs](docs/architecture.md) follows a prompt through the desktop, gateway, engine, and storage.

For changes to ownership, persistence, or process boundaries, check the [architecture decisions](docs/decisions/INDEX.md) and record any decision that supersedes the existing one.

## Before opening a PR

Run the tests for the area you changed. If your change affects the app or spans crates, follow [Build from source](README.md#build-from-source) for the runtime setup and run `cargo test --locked --workspace`. The [Build workflow](.github/workflows/build.yml) runs that suite on Linux, Windows, and macOS.

Describe the behavior that changed, how you verified it, and which platform you used. When a change affects setup, an interface, or a contributor workflow, update the page someone would use to learn it.

## Read your PR's checks

[PR triage](.github/workflows/pr-triage.yml) summarizes the current commit and suggests areas to review. Opening a PR or pushing changes starts triage only. After reviewing the latest commit, a maintainer applies the `run-ci` label once to run Build, Standards and Security. Every new push needs a fresh review and label. See [how to start PR checks](docs/development.md#what-ci-runs).

The CI review bot updates a separate comment when a check fails or gets cancelled. For each failed job it quotes the failing tests, compiler or Clippy errors, and untested code, with a link to the log. Start there before opening the logs yourself.

The checks most likely to surprise you:

- **Changed code is tested.** [cargo-mutants](https://mutants.rs) makes small breaking edits to the Rust lines your PR changed, such as replacing `&&` with `||` or a function body with a default value, and runs the tests after each. Every edit has to make some test fail. A surviving edit appears as an annotation like `crates/desktop/src/remote.rs:414 replace && with || in Connection::request`: add a test that fails with that edit and passes without it. To run it locally:

  ```sh
  git diff origin/main -- '*.rs' > pr.diff
  cargo mutants --workspace --in-diff pr.diff --profile mutants
  ```

- **Rust-only.** A new file in another language (Python, JavaScript and so on) or a new package manifest fails [the check](scripts/check-rust-only.sh). A genuinely needed one, such as a fixture or platform script, goes in [`.github/rust-only-allow`](.github/rust-only-allow) with the reason.
- **Documentation impact.** Some files must change together with the page that documents them. The failure names the file you changed and the page to update, for example `changes to scripts/package-macos.sh require one of: README.md, docs/development.md`. Run `python3 -B .standards/docs_policy/check.py --repo . --changed-from origin/main` to check before pushing.
- **Commit identity.** Commits must carry your GitHub identity, not a computer's account and host name. Set `user.name` and `user.email` (a GitHub noreply address works) before committing.

[SECURITY.md](SECURITY.md#checks-on-pull-requests) lists the security checks.
