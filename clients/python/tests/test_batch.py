"""Unit tests for BatchRunner: duplicate prompts, changed input, retries, and interruptions."""
from __future__ import annotations

from pathlib import Path
import sys

CLIENT_ROOT = Path(__file__).resolve().parents[1]
if str(CLIENT_ROOT) not in sys.path:
    sys.path.insert(0, str(CLIENT_ROOT))

import json
import tempfile
import unittest
from unittest.mock import MagicMock

from mercury_client.batch import BatchRunner
from mercury_client.client import Event
from mercury_client.trajectory import build_trajectory, normalize_trajectory


class TestBatchRunner(unittest.TestCase):
    def setUp(self):
        import os
        self._old_gateway_token = os.environ.get("MERCURY_GATEWAY_TOKEN")
        os.environ["MERCURY_GATEWAY_TOKEN"] = "fixture-token-1234567890abcdef"
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)

    def tearDown(self):
        import os
        if self._old_gateway_token is None:
            os.environ.pop("MERCURY_GATEWAY_TOKEN", None)
        else:
            os.environ["MERCURY_GATEWAY_TOKEN"] = self._old_gateway_token
        self.temp_dir.cleanup()

    def test_failed_retry_followed_by_success_keeps_success(self):
        dataset_file = self.root / "prompts.jsonl"
        dataset_file.write_text('{"prompt":"Retry prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_retry"

        # Attempt 1: Fails
        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "failed",
            "error": "Temporary provider glitch",
            "output": "",
            "events": [],
        })
        res1 = runner1.run()
        self.assertEqual(res1["failed_count"], 1)
        self.assertEqual(res1["completed_count"], 0)

        # Attempt 2: Succeeds on retry
        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Success on retry",
            "events": [],
        })
        res2 = runner2.run()
        self.assertEqual(res2["completed_count"], 1)
        self.assertEqual(res2["failed_count"], 0)

        # Verify trajectories.jsonl contains the SUCCESS, not the failure
        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 1)
        self.assertTrue(traj_lines[0]["completed"])
        self.assertEqual(traj_lines[0]["conversations"][-1]["value"], "Success on retry")
        self.assertNotIn("error", traj_lines[0])

    def test_changed_input_at_same_index_executes_new_prompt(self):
        dataset_file = self.root / "prompts_changed.jsonl"
        dataset_file.write_text('{"prompt":"Initial prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_changed"

        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Initial answer",
            "events": [],
        })
        runner1.run()

        # Now replace the prompt at index 0 in the dataset
        dataset_file.write_text('{"prompt":"Replaced prompt"}\n', encoding="utf-8")

        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Replaced answer",
            "events": [],
        })
        res2 = runner2.run()

        # Must execute the replaced prompt (not zero calls)
        self.assertEqual(runner2.client.run_conversation.call_count, 1)
        self.assertEqual(res2["completed_count"], 1)

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 1)
        self.assertEqual(traj_lines[0]["conversations"][0]["value"], "Replaced prompt")
        self.assertEqual(traj_lines[0]["conversations"][-1]["value"], "Replaced answer")

    def test_duplicate_prompts_across_rows(self):
        dataset_file = self.root / "prompts_dup.jsonl"
        # Rows 0 and 1 have identical prompt text
        dataset_file.write_text('{"prompt":"Same question"}\n{"prompt":"Same question"}\n', encoding="utf-8")
        out_dir = self.root / "out_dup"

        runner = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Same answer",
            "events": [],
        })
        res = runner.run()

        # Both rows must be executed and recorded
        self.assertEqual(runner.client.run_conversation.call_count, 2)
        self.assertEqual(res["completed_count"], 2)

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 2)
        self.assertEqual(traj_lines[0]["prompt_index"], 0)
        self.assertEqual(traj_lines[1]["prompt_index"], 1)

    def test_interruption_mid_batch_and_persisted_identity(self):
        dataset_file = self.root / "prompts_inter.jsonl"
        dataset_file.write_text('{"prompt":"Item 1"}\n{"prompt":"Item 2"}\n{"prompt":"Item 3"}\n', encoding="utf-8")
        out_dir = self.root / "out_inter"

        # Interrupt after item 1 in a batch of 3
        runner1 = BatchRunner(dataset_file=dataset_file, batch_size=3, output_dir=out_dir, interrupt_after=1, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Answer 1",
            "events": [],
            "run_id": "run-item-1",
        })
        res1 = runner1.run()
        self.assertTrue(res1["interrupted"])
        self.assertEqual(res1["completed_count"], 1)

        # Check admitted_runs persisted
        checkpoint = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertTrue(len(checkpoint.get("admitted_runs", {})) > 0)

        # Resume
        runner2 = BatchRunner(dataset_file=dataset_file, batch_size=3, output_dir=out_dir, resume=True, auto_approve=True)
        call_count = 0

        def mock_resume(prompt, **kwargs):
            nonlocal call_count
            call_count += 1
            return {
                "status": "completed",
                "output": f"Answer for {prompt}",
                "events": [],
                "run_id": f"run-{call_count}",
            }

        runner2.client.run_conversation = MagicMock(side_effect=mock_resume)
        res2 = runner2.run()

        # Items 2 and 3 executed (Item 1 was not re-executed)
        self.assertEqual(runner2.client.run_conversation.call_count, 2)
        self.assertEqual(res2["completed_count"], 3)
        self.assertFalse(res2["interrupted"])

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 3)

    def test_preserve_actual_tool_id_and_bounded_preview(self):
        mock_events = [
            Event(
                id="c1",
                event="tool.started",
                data={
                    "tool": "terminal",
                    "tool_id": "gateway_tool_call_789",
                    "preview": "bounded command preview",
                },
            ),
            Event(
                id="c2",
                event="tool.completed",
                data={
                    "tool": "terminal",
                    "tool_id": "gateway_tool_call_789",
                    "preview": "bounded result output",
                    "error": False,
                },
            ),
        ]
        traj = build_trajectory(
            prompt_index=0,
            prompt="Run command",
            events=mock_events,
            terminal_state={"status": "completed", "output": "Done"},
        )
        # Actual tool ID and bounded preview must be preserved
        tool_call = traj["conversations"][1]["tool_calls"][0]
        self.assertEqual(tool_call["id"], "gateway_tool_call_789")
        self.assertEqual(tool_call["function"]["arguments"], "bounded command preview")

        tool_msg = traj["conversations"][2]
        self.assertEqual(tool_msg["value"], "bounded result output")
        self.assertEqual(tool_msg["tool_id"], "gateway_tool_call_789")

        # After normalization, IDs are made deterministic
        norm = normalize_trajectory(traj)
        self.assertEqual(norm["conversations"][1]["tool_calls"][0]["id"], "call_0")
        self.assertEqual(norm["conversations"][2]["tool_id"], "call_0")


    def test_checkpoint_never_persists_token_and_resume_without_token_fails(self):
        dataset_file = self.root / "prompts_token_test.jsonl"
        dataset_file.write_text('{"prompt":"Secret token prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_token_test"
        secret_token = "secret-token-do-not-leak-1234567890abcdef"

        runner = BatchRunner(
            dataset_file=dataset_file,
            output_dir=out_dir,
            token=secret_token,
            auto_approve=True,
        )
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Done",
            "events": [],
        })
        res = runner.run()
        self.assertEqual(res["completed_count"], 1)

        # 1. Assert NO file under output_dir contains the token
        for p in out_dir.rglob("*"):
            if p.is_file():
                file_text = p.read_text(encoding="utf-8")
                self.assertNotIn(secret_token, file_text, f"Token leaked in {p.name}")

        # 2. Start a resume without a token: assert it fails clearly instead of reading from checkpoint
        with tempfile.TemporaryDirectory() as empty_env_dir:
            import os
            old_env_token = os.environ.pop("MERCURY_GATEWAY_TOKEN", None)
            try:
                runner_no_token = BatchRunner(
                    dataset_file=dataset_file,
                    output_dir=out_dir,
                    resume=True,
                    token=None,
                    data_dir=empty_env_dir,
                )
                runner_no_token.client.token = None
                from mercury_client.errors import MercuryError
                with self.assertRaises(MercuryError) as cm:
                    runner_no_token.run()
                self.assertIn("token", str(cm.exception).lower())

                # 3. Legacy checkpoint containing a token is scrubbed on load and never trusted.
                checkpoint_path = out_dir / "checkpoint.json"
                legacy = json.loads(checkpoint_path.read_text(encoding="utf-8"))
                legacy["token"] = secret_token
                checkpoint_path.write_text(json.dumps(legacy, indent=2), encoding="utf-8")
                runner_migrate = BatchRunner(
                    dataset_file=dataset_file,
                    output_dir=out_dir,
                    resume=True,
                    token=None,
                    data_dir=empty_env_dir,
                )
                runner_migrate.client.token = None
                with self.assertRaises(MercuryError):
                    runner_migrate.run()
                self.assertNotIn(secret_token, checkpoint_path.read_text(encoding="utf-8"))
            finally:
                if old_env_token is not None:
                    os.environ["MERCURY_GATEWAY_TOKEN"] = old_env_token


if __name__ == "__main__":
    unittest.main()
