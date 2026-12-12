#!/usr/bin/env bash
# Writes the porting brief for one batch of upstream agent commits: what changed upstream,
# grouped by where it lands in Mercury, for whoever ports it to Rust in the sync PR.
# Usage: scripts/upstream-brief.sh <upstream-checkout> <from-sha> <to-sha>
set -euo pipefail
src=${1:?upstream checkout}; from=${2:?from}; to=${3:?to}
repo=https://github.com/NousResearch/hermes-agent

home() {
  case $1 in
    apps/desktop/*|web/*|ui-tui/*|tui_gateway/*) echo "crates/desktop (UI)";;
    gateway/platforms/*|plugins/platforms/*) echo "crates/plugins (messaging platforms)";;
    gateway/*) echo "crates/gateway";;
    run_agent.py|agent/*|model_tools.py|toolsets.py|tools/*|providers/*) echo "crates/engine";;
    persistence/*|hermes_state*|cron/*) echo "crates/library";;
    plugins/*|plugin-catalog/*|skills/*|optional-skills/*) echo "crates/engine (plugins and skills)";;
    cli.py|hermes_cli/*|acp_adapter/*) echo "CLI (usually nothing to port; check for desktop-visible behaviour)";;
    tests/*|evals/*) echo "Tests (port the behaviour they pin, as Rust tests)";;
    website/*|*.md|docs/*) echo "Docs only";;
    .github/*|scripts/*|pm/*|pyproject.toml|uv.lock|*.lock) echo "Upstream tooling (nothing to port)";;
    *) echo "Other";;
  esac
}

count=$(git -C "$src" rev-list --count --first-parent "$from..$to")
cat <<HEAD
# Upstream port: \`${from:0:10}\`..\`${to:0:10}\`

$count upstream commits ([compare]($repo/compare/$from...$to)).

Port each change that matters to Mercury into Rust, in the crate named below, with a Rust test for
the behaviour. Mercury's UI is iced, so desktop changes are re-made in \`crates/desktop\`, not
copied: keep upstream's behaviour and copy, adjust what iced cannot do and note it in
\`FEATURE_PARITY.md\`. The Rust-only check fails this PR until it carries Rust,
unless nothing here applies: then replace this line with \`Port: none needed\` and why.

## Commits

HEAD
git -C "$src" log --first-parent --reverse --format="- [\`%h\`]($repo/commit/%H) %s" "$from..$to"
echo
echo "## Changed upstream, by where it lands"
git -C "$src" diff --name-only "$from" "$to" | while IFS= read -r path; do printf '%s\t%s\n' "$(home "$path")" "$path"; done \
  | sort | awk -F'\t' '$1 != last { printf "\n### %s\n\n", $1; last = $1 } { n[$1]++; if (n[$1] <= 60) printf "- `%s`\n", $2; else if (n[$1] == 61) print "- (more in the compare link)" }'
