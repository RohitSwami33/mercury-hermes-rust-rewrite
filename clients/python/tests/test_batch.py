"""Unit tests for BatchRunner, checkpointing, resumption, and trajectory normalization."""
from __future__ import annotations

from pathlib import Path
import sys

CLIENT_ROOT = Path(__file__).resolve().parents[1]
if str(CLIENT_ROOT) not in sys.path:
    sys.path.insert(0, str(CLIENT_ROOT))

import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import MagicMock, patch

from mercury_client.batch import BatchRunner
from mercury_client.trajectory import build_trajectory, normalize_trajectory


class TestBatchRunner(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.dataset_file = self.root / "test_prompts.jsonl"
        self.prompts = [
            "Write quicksort in python",
            "Explain quantum computing",
            "This prompt will fail",
            "Calculate 10 factorial",
        ]
        with self.dataset_file.open("w", encoding="utf-8") as stream:
            for p in self.prompts:
                stream.write(json.dumps({"prompt": p}) + "\n")

    def tearDown(self):
        self.temp_dir.cleanup()

    def mock_run_conversation(self, prompt: str, **kwargs):
        if "fail" in prompt:
            return {
                "status": "failed",
                "error": "Simulated provider refusal error",
                "output": "",
                "events": [],
            }
        return {
            "status": "completed",
            "output": f"Answer for: {prompt}",
            "events": [],
        }

    def test_trajectory_normalization(self):
        traj1 = {
            "prompt_index": 0,
            "conversations": [
                {"from": "human", "value": "test"},
                {"from": "gpt", "value": "calling tool", "tool_calls": [{"id": "dynamic_call_987", "type": "function", "function": {"name": "terminal", "arguments": "{}"}}]},
                {"from": "tool", "value": "output"},
                {"from": "gpt", "value": "done"},
            ],
            "metadata": {"batch_num": 0, "timestamp": "2026-12-20T14:32:10Z", "model": "test-model"},
            "completed": True,
            "partial": False,
        }
        traj2 = {
            "prompt_index": 0,
            "conversations": [
                {"from": "human", "value": "test"},
                {"from": "gpt", "value": "calling tool", "tool_calls": [{"id": "different_call_123", "type": "function", "function": {"name": "terminal", "arguments": "{}"}}]},
                {"from": "tool", "value": "output"},
                {"from": "gpt", "value": "done"},
            ],
            "metadata": {"batch_num": 0, "timestamp": "2026-12-20T19:55:00Z", "model": "test-model"},
            "completed": True,
            "partial": False,
        }

        norm1 = normalize_trajectory(traj1)
        norm2 = normalize_trajectory(traj2)
        self.assertEqual(norm1, norm2)
        self.assertEqual(norm1["metadata"]["timestamp"], "2026-01-01T00:00:00Z")
        self.assertEqual(norm1["conversations"][1]["tool_calls"][0]["id"], "call_0")

    def test_batch_interruption_and_resume(self):
        out_dir = self.root / "batch_out"

        runner1 = BatchRunner(
            dataset_file=self.dataset_file,
            batch_size=2,
            output_dir=out_dir,
            interrupt_after=2,  # Interrupt after prompt 0 and prompt 1
        )
        runner1.client.run_conversation = MagicMock(side_effect=self.mock_run_conversation)

        stats1 = runner1.run()
        self.assertTrue(stats1["interrupted"])
        self.assertEqual(stats1["processed_count"], 2)
        self.assertEqual(stats1["completed_count"], 2)

        checkpoint_path = out_dir / "checkpoint.json"
        self.assertTrue(checkpoint_path.is_file())
        checkpoint = json.loads(checkpoint_path.read_text(encoding="utf-8"))
        self.assertEqual(checkpoint["completed_indices"], [0, 1])

        # Resume run
        runner2 = BatchRunner(
            dataset_file=self.dataset_file,
            batch_size=2,
            output_dir=out_dir,
            resume=True,
            normalize=True,
        )
        runner2.client.run_conversation = MagicMock(side_effect=self.mock_run_conversation)

        stats2 = runner2.run()
        self.assertFalse(stats2["interrupted"])
        self.assertEqual(stats2["total_samples"], 4)
        self.assertEqual(stats2["processed_count"], 4)
        self.assertEqual(stats2["completed_count"], 3)  # 0, 1, 3
        self.assertEqual(stats2["failed_count"], 1)     # 2

        # Verify runner2 was only called for prompt 2 and 3 (0 and 1 were skipped!)
        self.assertEqual(runner2.client.run_conversation.call_count, 2)

        # Verify trajectories.jsonl
        trajectories_file = out_dir / "trajectories.jsonl"
        self.assertTrue(trajectories_file.is_file())
        lines = [json.loads(line) for line in trajectories_file.read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(lines), 4)

        # Check prompt indices and deduplication: exactly [0, 1, 2, 3] once each
        indices = [entry["prompt_index"] for entry in lines]
        self.assertEqual(indices, [0, 1, 2, 3])

        # Check failed entry contains failure reason
        failed_entry = next(e for e in lines if e["prompt_index"] == 2)
        self.assertFalse(failed_entry["completed"])
        self.assertIn("Simulated provider refusal error", failed_entry["error"])

        # Check completed entry
        completed_entry = next(e for e in lines if e["prompt_index"] == 0)
        self.assertTrue(completed_entry["completed"])
        self.assertEqual(completed_entry["metadata"]["timestamp"], "2026-01-01T00:00:00Z")


if __name__ == "__main__":
    unittest.main()
