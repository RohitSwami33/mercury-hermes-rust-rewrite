# Keeping up with Hermes Agent

Mercury follows [Hermes Agent](https://github.com/NousResearch/hermes-agent) by porting its changes
to Rust, a batch at a time:

1. **Sync** (`.github/workflows/upstream-sync.yml`, manual only): takes the next batch of upstream
   commits after `UPSTREAM_REF` and opens a draft PR on `upstream-sync/<sha>` holding the porting
   brief (`ports/<date>-<sha>.md`, made by `scripts/upstream-brief.sh`) and the new `UPSTREAM_REF`.
   One sync PR is open at a time, so batches land in order.
   Start it in GitHub Actions with **Upstream sync → Run workflow** on `main`, or run
   `gh workflow run upstream-sync.yml --repo itsflownium/mercury-hermes-rust-rewrite -f batch=1200`.
   The batch input defaults to 1,200 commits. The separate Hermes Cloud publisher, broker and
   porting schedule continue independently.
2. **Port**: re-make what matters in Rust, in the crate the brief names, with Rust tests. Desktop
   changes are rebuilt in iced; what iced cannot do is adjusted and noted in
   `crates/desktop/FEATURE_PARITY.md`.
3. **Rust-only check** (`scripts/check-rust-only.sh`, the `rust-only` job in `build.yml`): every PR and
   every push to main fails if it adds another language's source, another ecosystem's package
   manifest, or a Cargo dependency on a different UI or runtime stack. A sync PR also fails until it
   carries Rust, or a line of its brief starts with `Port: none needed` and says why. The stack pieces
   Mercury already uses on purpose are listed in `.github/rust-only-allow`.
4. **Ship**: merging to main publishes a release (the `release` job needs the Rust-only check). Apps
   with automatic checking on find it at startup and every six hours while running, and offer it in
   Settings › About; installing stays the person's choice.

`UPSTREAM_REF` starts at the upstream commit Mercury's stock comparisons are pinned to.
