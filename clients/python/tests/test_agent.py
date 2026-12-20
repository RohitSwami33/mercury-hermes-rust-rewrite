"""Unit tests for AIAgent, unsupported options, and tool restrictions."""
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

from mercury_client.agent import AIAgent
from mercury_client.client import Event
from mercury_client.errors import MercuryApprovalRequired


class TestAIAgent(unittest.TestCase):
    def setUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)

    def tearDown(self):
        self.temp_dir.cleanup()

    def test_reject_unsupported_options_before_starting_work(self):
        # Must reject skip_memory, skip_context_files, and ephemeral_system_prompt
        with self.assertRaises(ValueError) as cm:
            AIAgent(skip_memory=True)
        self.assertIn("skip_memory", str(cm.exception))

        with self.assertRaises(ValueError) as cm:
            AIAgent(skip_context_files=True)
        self.assertIn("skip_context_files", str(cm.exception))

        with self.assertRaises(ValueError) as cm:
            AIAgent(ephemeral_system_prompt="Custom prompt")
        self.assertIn("ephemeral_system_prompt", str(cm.exception))

    def test_default_auto_approve_is_false(self):
        agent = AIAgent(model="fixture-model")
        self.assertFalse(agent.auto_approve)

    def test_disabled_tool_on_permissive_profile(self):
        agent = AIAgent(
            model="fixture-model",
            disabled_toolsets=["terminal"],
            auto_approve=True,
        )
        # Permissive profile offers terminal=True and web=True
        agent.client.get_toolsets = MagicMock(return_value=[
            {"name": "terminal", "enabled": True},
            {"name": "web", "enabled": True},
        ])
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        agent.client.start_run = MagicMock(return_value={"run_id": "r-1", "session_id": "s-1"})

        # Pending controls has tool_name="terminal"
        agent.client.get_run = MagicMock(return_value={
            "status": "waiting_for_approval",
            "pending_controls": [{"prompt_id": "p-1", "tool_name": "terminal", "execution_generation": 1}],
        })

        captured_on_approval = None

        def mock_run_conversation(**kwargs):
            nonlocal captured_on_approval
            captured_on_approval = kwargs.get("on_approval")
            # Invoke the callback
            choice = captured_on_approval("p-1", 1, ["once", "deny"])
            return {
                "final_response": "Denied execution",
                "session_id": "s-1",
                "run_id": "r-1",
                "status": "completed",
                "events": [],
            }

        agent.client.run_conversation = MagicMock(side_effect=mock_run_conversation)
        res = agent.run_conversation("Run terminal command")
        # Verify that on_approval denied the terminal tool even though auto_approve=True
        self.assertIsNotNone(captured_on_approval)
        choice = captured_on_approval("p-1", 1, ["once", "deny"])
        self.assertEqual(choice, "deny")

    def test_requested_enabled_toolset_disabled_on_profile_raises(self):
        agent = AIAgent(
            model="fixture-model",
            enabled_toolsets=["restricted_tool"],
            auto_approve=True,
        )
        agent.client.get_toolsets = MagicMock(return_value=[
            {"name": "restricted_tool", "enabled": False},
        ])
        with self.assertRaises(ValueError) as cm:
            agent.chat("Test")
        self.assertIn("restricted_tool", str(cm.exception))


    def test_reject_conversation_history_and_system_message_in_run_conversation(self):
        agent = AIAgent(model="fixture-model", auto_approve=True)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})

        # Non-empty conversation_history must raise ValueError
        with self.assertRaises(ValueError) as cm:
            agent.run_conversation(
                user_message="Hello",
                conversation_history=[{"role": "user", "content": "Past message"}],
            )
        self.assertIn("conversation_history", str(cm.exception))

        # Non-empty system_message must raise ValueError
        with self.assertRaises(ValueError) as cm:
            agent.run_conversation(
                user_message="Hello",
                system_message="You are a pirate",
            )
        self.assertIn("system_message", str(cm.exception))

        # Normal run does not claim/fabricate context that was not sent
        agent.client.run_conversation = MagicMock(return_value={
            "final_response": "Hello there!",
            "session_id": "s-1",
            "run_id": "r-1",
            "status": "completed",
            "events": [],
        })
        res = agent.run_conversation(user_message="Hello")
        messages = res["messages"]
        self.assertEqual(len(messages), 2)
        self.assertEqual(messages[0], {"role": "user", "content": "Hello"})
        self.assertEqual(messages[1], {"role": "assistant", "content": "Hello there!"})


if __name__ == "__main__":
    unittest.main()
