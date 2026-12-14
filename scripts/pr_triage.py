"""Summarize PR metadata without reading or executing files from the PR."""

import json
import os
import re
import subprocess

MARKER = "<!-- mercury-pr-triage -->"


def api(path, *args):
    data = subprocess.check_output(["gh", "api", path, *args])
    return json.loads(data) if data else None


def rows(path):
    for page in api(path + "?per_page=100", "--paginate", "--slurp"):
        yield from page


def summary(pr, files):
    # File names are untrusted. Only emit fixed prompts, counts and GitHub's SHA.
    paths = {f[key] for f in files for key in ("filename", "previous_filename") if key in f}
    prompts = []
    if any(p.startswith((".github/", "scripts/", ".standards/")) for p in paths):
        prompts.append("Review CI permissions, automation and release impact.")
    if any(p.endswith(("Cargo.toml", "Cargo.lock")) for p in paths):
        prompts.append("Check dependency and lockfile changes.")
    if any(p.startswith(("crates/engine/", "crates/gateway/", "crates/library/")) for p in paths):
        prompts.append("Check runtime behavior and whether new features belong in Core or a plugin.")
    if any(p.startswith("crates/providers/") for p in paths):
        prompts.append("Check provider compatibility and native or stock availability.")
    if any(p.startswith("crates/plugins/") for p in paths):
        prompts.append("Check plugin boundaries, defaults and opt-out behavior.")
    if any(p.startswith("crates/desktop/") for p in paths):
        prompts.append("Check desktop interaction and platform regressions.")
    if len(files) < pr["changed_files"]:
        prompts.append("GitHub returned a partial file list. Review the full diff locally.")
    state = "Draft" if pr["draft"] else "Ready for review"
    count = pr["changed_files"]
    return "\n".join([
        MARKER,
        f"### PR triage · {state}",
        f"`{pr['head']['sha'][:10]}` · {count} {'file' if count == 1 else 'files'} · +{pr['additions']} / -{pr['deletions']}",
        "",
        *prompts,
        "Review the diff and regression coverage for this commit before running CI.",
        "",
        "Maintainers can apply `run-ci` once to start Build, Standards and Security. "
        "A new push needs another review and label. Check the current commit's Checks tab for results.",
    ])


def handle(repo, event):
    run = event.get("workflow_run")
    if run is None:
        number = int(event["inputs"]["pr"])
    else:
        # Treat the run name as a hint. A fork may edit its own workflow.
        match = re.fullmatch(r"PR ([1-9][0-9]{0,9})", run["display_title"])
        if not match:
            return
        number = int(match[1])
        if run.get("pull_requests") and not any(p["number"] == number for p in run["pull_requests"]):
            return
    triage(repo, number, run)


def triage(repo, number, run=None):
    pull = f"repos/{repo}/pulls/{number}"
    issue = f"repos/{repo}/issues/{number}"
    pr = api(pull)
    if pr["state"] != "open":
        return
    head = pr["head"]
    if run and (not head["repo"] or not run["head_repository"]
                or head["repo"]["id"] != run["head_repository"]["id"]
                or head["ref"] != run["head_branch"]
                or head["sha"] != run["head_sha"]):
        return
    # CI uses the label event itself. Removing the label permits another request.
    if any(label["name"] == "run-ci" for label in pr["labels"]):
        api(issue + "/labels/run-ci", "--method", "DELETE")
    body = summary(pr, list(rows(pull + "/files")))
    comment = next((c for c in rows(issue + "/comments")
                    if c["user"]["login"] == "github-actions[bot]" and c["body"].startswith(MARKER)), None)
    if comment and comment["body"] == body:
        return
    # A push or draft transition while reading the file list queues fresh triage.
    current = api(pull)
    if current["state"] != "open" or current["head"]["sha"] != pr["head"]["sha"] or current["draft"] != pr["draft"]:
        return
    if comment:
        api(f"repos/{repo}/issues/comments/{comment['id']}", "--method", "PATCH", "-f", "body=" + body)
    else:
        api(issue + "/comments", "--method", "POST", "-f", "body=" + body)


if __name__ == "__main__":
    with open(os.environ["GITHUB_EVENT_PATH"], encoding="utf-8") as stream:
        handle(os.environ["GITHUB_REPOSITORY"], json.load(stream))
