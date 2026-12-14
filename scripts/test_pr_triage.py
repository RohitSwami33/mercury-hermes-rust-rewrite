"""Offline fixtures for the default-branch PR triage bot."""

import unittest
from unittest.mock import patch

import pr_triage as bot


class Triage(unittest.TestCase):
    def setUp(self):
        self.pr = {
            "state": "open", "draft": False, "head": {"sha": "a" * 40},
            "changed_files": 2, "additions": 5, "deletions": 1,
        }
        self.files = [{"filename": "crates/engine/src/lib.rs"}, {"filename": "Cargo.lock"}]
        self.comment = {"id": 42, "user": {"login": "github-actions[bot]"}, "body": bot.MARKER}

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
