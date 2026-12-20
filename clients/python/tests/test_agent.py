"""Unit tests for AIAgent."""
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
from unittest.mock import MagicMock

from mercury_client.agent import AIAgent
from mercury_client.client import Event


class TestAIAgent(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)

    def tearDown(self):
        self.temp_dir.cleanup()

    def test_agent_chat_and_messages(self):
        traj_file = self.root / "traj.jsonl"
        agent = AIAgent(
            model="fixture-model",
            save_trajectories=True,
            trajectory_file=traj_file,
        )

        mock_events = [
            Event(id="1", event="tool.started", data={"tool": "terminal", "arguments": '{"command":"dir"}'}),
            Event(id="2", event="tool.completed", data={"tool": "terminal", "preview": "file.txt", "error": False}),
            Event(id="3", event="run.completed", data={"status": "completed", "output": "Found file.txt"}),
        ]

        agent.client.create_session = MagicMock(return_value={"id": "session-mock"})
        agent.client.run_conversation = MagicMock(return_value={
            "final_response": "Found file.txt",
            "session_id": "session-mock",
            "run_id": "run-mock",
            "status": "completed",
            "events": mock_events,
        })

        reply = agent.chat("Search for file.txt")
        self.assertEqual(reply, "Found file.txt")

        # Verify trajectory file was written
        self.assertTrue(traj_file.is_file())
        saved = json.loads(traj_file.read_text(encoding="utf-8").strip())
        self.assertEqual(saved["prompt_index"], 0)
        self.assertTrue(saved["completed"])
        self.assertEqual(saved["toolsets_used"], ["terminal"])
        self.assertEqual(saved["tool_stats"]["terminal"]["count"], 1)

        # Test run_conversation with system_message and history
        res = agent.run_conversation(
            user_message="Second turn",
            system_message="You are helpful",
            conversation_history=[{"role": "user", "content": "First turn"}, {"role": "assistant", "content": "First reply"}],
        )
        messages = res["messages"]
        self.assertEqual(messages[0]["role"], "user")
        self.assertEqual(messages[1]["role"], "assistant")
        self.assertEqual(messages[2]["role"], "system")
        self.assertEqual(messages[3]["role"], "user")


if __name__ == "__main__":
    unittest.main()
