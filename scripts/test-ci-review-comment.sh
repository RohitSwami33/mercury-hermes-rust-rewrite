#!/usr/bin/env bash
# Exercise repository selection without GitHub credentials or comment writes.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "api repos/fork/repo/commits/head/pulls")
    jq -r "${!#}" <<'JSON'
[
  {"number":610,"base":{"repo":{"full_name":"upstream/repo"}},"head":{"sha":"head"},"state":"open"},
  {"number":1,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"old"},"state":"open"},
  {"number":2,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"head"},"state":"closed"},
  {"number":3,"base":{"repo":{"full_name":"Fork/repo"}},"head":{"sha":"head"},"state":"open"},
  {"number":4,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"head"},"state":"open"}
]
JSON
    ;;
  "api repos/fork/repo/pulls/$EXPECTED") echo head ;;
  "api repos/fork/repo/actions/runs?"*) exit 0 ;;
  *) echo "Unexpected GitHub call: $*" >&2; exit 1 ;;
esac
MOCK
chmod +x "$tmp/gh"
export PATH="$tmp:$PATH" DRY_RUN=1
check_target() {
  EXPECTED="$2" bash "$here/ci-review-comment.sh" fork/repo head "$1" |
    grep -q '^No CI workflows yet for head'
}
check_target 610 3
check_target '' 3
check_target 4 4
