"""Offline fixtures for the default-branch PR triage bot."""

import unittest
from unittest.mock import patch

import pr_triage as bot


class Triage(unittest.TestCase):
    def setUp(self):
        self.pr = {
            "state": "open", "draft": False, "labels": [],
            "head": {"sha": "a" * 40, "ref": "topic", "repo": {"id": 42}},
            "changed_files": 2, "additions": 5, "deletions": 1,
        }
        self.files = [{"filename": "crates/engine/src/lib.rs"}, {"filename": "Cargo.lock"}]
        self.comment = {"id": 42, "user": {"login": "github-actions[bot]"}, "body": bot.MARKER}

    def test_fork_signal_needs_no_associated_pull_request_and_rearms_once(self):
        run = {"display_title": "PR 7", "pull_requests": [], "head_repository": {"id": 42},
               "head_branch": "topic", "head_sha": "a" * 40}
        with patch.object(bot, "api", side_effect=[
            dict(self.pr, labels=[{"name": "run-ci"}]), [], [self.files], [[]], self.pr, {}
        ]) as api:
            bot.handle("org/repo", {"workflow_run": run})
        writes = [c.args for c in api.call_args_list if "--method" in c.args]
        self.assertEqual(writes[0], ("repos/org/repo/issues/7/labels/run-ci", "--method", "DELETE"))
        self.assertEqual(writes[1][:3], ("repos/org/repo/issues/7/comments", "--method", "POST"))
        self.assertEqual(len(writes), 2)

    def test_run_name_cannot_redirect_a_write_or_clear_another_label(self):
        run = {"display_title": "PR 7", "head_repository": {"id": 42},
               "head_branch": "topic", "head_sha": "a" * 40}
        for field, value in [("head_repository", {"id": 41}), ("head_repository", None),
                             ("head_branch", "other"), ("head_sha", "b" * 40)]:
            with self.subTest(field=field), patch.object(
                bot, "api", return_value=dict(self.pr, labels=[{"name": "run-ci"}])
            ) as api:
                bot.handle("org/repo", {"workflow_run": {**run, field: value}})
                api.assert_called_once_with("repos/org/repo/pulls/7")
        with patch.object(bot, "api") as api:
            bot.handle("org/repo", {"workflow_run": {**run, "display_title": "PR 7/labels"}})
            bot.handle("org/repo", {"workflow_run": {**run, "pull_requests": [{"number": 8}]}})
            api.assert_not_called()

    def test_label_cleanup_accepts_an_empty_response(self):
        with patch.object(bot.subprocess, "check_output", return_value=b""):
            self.assertIsNone(bot.api("repos/org/repo/issues/7/labels/run-ci", "--method", "DELETE"))

    def test_manual_refresh_skips_an_unchanged_summary(self):
        comment = dict(self.comment, body=bot.summary(self.pr, self.files))
        with patch.object(bot, "api", side_effect=[self.pr, [self.files], [[comment]]]) as api:
            bot.handle("org/repo", {"inputs": {"pr": "7"}})
            self.assertFalse(any("--method" in c.args for c in api.call_args_list))

    def test_renamed_paths_are_classified_without_echoing_user_text(self):
        body = bot.summary(dict(self.pr, draft=True), [
            {"filename": "docs/@someone.md", "previous_filename": ".github/workflows/old.yml"}
        ])
        self.assertIn("Draft", body)
        self.assertIn("CI permissions", body)
        self.assertIn("partial file list", body)
        self.assertNotIn("@someone", body)

    def exercise(self, comments, current):
        with patch.object(bot, "api", side_effect=[
            self.pr, [self.files[:1], self.files[1:]], comments, current, {}
        ]) as api:
            bot.triage("org/repo", 7)
            return [c.args for c in api.call_args_list if "--method" in c.args]

    def test_user_comment_cannot_redirect_edit(self):
        writes = self.exercise([[dict(self.comment, user={"login": "contributor"})]], self.pr)
        self.assertEqual(len(writes), 1)
        self.assertEqual(writes[0][:3], ("repos/org/repo/issues/7/comments", "--method", "POST"))
        for text in ("Core", "lockfile", "run-ci", "aaaaaaaaaa"):
            self.assertIn(text, writes[0][-1])

    def test_refreshes_one_bot_comment_and_leaves_unchanged_summary_alone(self):
        writes = self.exercise([[], [self.comment]], self.pr)
        self.assertEqual(len(writes), 1)
        self.assertEqual(writes[0][:3], ("repos/org/repo/issues/comments/42", "--method", "PATCH"))
        self.comment["body"] = bot.summary(self.pr, self.files)
        self.assertEqual(self.exercise([[self.comment]], self.pr), [])

    def test_push_close_or_draft_change_during_lookup_drops_stale_report(self):
        for change in ({"head": {"sha": "b" * 40}}, {"draft": True}, {"state": "closed"}):
            self.assertEqual(self.exercise([[]], {**self.pr, **change}), [])


if __name__ == "__main__":
    unittest.main()
