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
        agent = AIAgent()
        self.assertFalse(agent.auto_approve)

    def test_disabled_tool_on_permissive_profile(self):
        agent = AIAgent(
            disabled_toolsets=["terminal"],
            auto_approve=True,
        )
        # Permissive profile offers terminal=True and web=True
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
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
            enabled_toolsets=["restricted_tool"],
            auto_approve=True,
        )
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
        agent.client.get_toolsets = MagicMock(return_value=[
            {"name": "restricted_tool", "enabled": False},
        ])
        with self.assertRaises(ValueError) as cm:
            agent.chat("Test")
        self.assertIn("restricted_tool", str(cm.exception))


    def test_reject_conversation_history_and_system_message_in_run_conversation(self):
        agent = AIAgent(auto_approve=True)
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

    def _make_real_toolsets(self, file_enabled=True, terminal_enabled=True):
        return [
            {
                "name": "file",
                "description": "Read and change files",
                "tool_count": 5,
                "enabled": file_enabled,
                "tools": ["list_directory", "read_file", "write_file", "patch", "search_files"],
            },
            {
                "name": "terminal",
                "description": "Run commands",
                "tool_count": 2,
                "enabled": terminal_enabled,
                "tools": ["terminal", "process_manage"],
            },
            {
                "name": "skills",
                "description": "Skills",
                "tool_count": 3,
                "enabled": True,
                "tools": ["skills_list", "skill_view", "skill_manage"],
            },
            {
                "name": "memory",
                "description": "Memory",
                "tool_count": 1,
                "enabled": True,
                "tools": ["memory"],
            },
        ]

    def _approval_choice(self, agent, toolsets, tool_name):
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
        agent.client.get_toolsets = MagicMock(return_value=toolsets)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        captured = {}

        def fake_run_conversation(prompt, session_id=None, auto_approve=False, on_approval=None, **kwargs):
            captured["on_approval"] = on_approval
            captured["get_run"] = agent.client.get_run
            on_approval("p-1", 1, ["once", "deny"], tool_name)
            return {
                "final_response": "done",
                "session_id": "s-1",
                "run_id": "r-1",
                "status": "completed",
                "events": [],
            }

        agent.client.run_conversation = MagicMock(side_effect=fake_run_conversation)
        agent.run_conversation("test")
        return captured["on_approval"]("p-1", 1, ["once", "deny"], tool_name)

    def test_real_toolset_shape_disabled_file_group_denies_file_tools(self):
        toolsets = self._make_real_toolsets()
        agent = AIAgent(disabled_toolsets=["file"], auto_approve=True)
        self.assertEqual(self._approval_choice(agent, toolsets, "read_file"), "deny")
        self.assertEqual(self._approval_choice(agent, toolsets, "write_file"), "deny")
        self.assertEqual(self._approval_choice(agent, toolsets, "terminal"), "once")

    def test_real_toolset_shape_enabled_file_group_permits_file_tools(self):
        toolsets = self._make_real_toolsets()
        agent = AIAgent(enabled_toolsets=["file"], auto_approve=True)
        self.assertEqual(self._approval_choice(agent, toolsets, "read_file"), "once")
        self.assertEqual(self._approval_choice(agent, toolsets, "terminal"), "deny")

    def test_disabled_terminal_group_denies_terminal_and_process_manage(self):
        toolsets = self._make_real_toolsets()
        agent = AIAgent(disabled_toolsets=["terminal"], auto_approve=True)
        self.assertEqual(self._approval_choice(agent, toolsets, "terminal"), "deny")
        self.assertEqual(self._approval_choice(agent, toolsets, "process_manage"), "deny")

    def test_unresolved_tool_under_restrictions_does_not_fall_through_to_approval(self):
        toolsets = self._make_real_toolsets()
        agent = AIAgent(disabled_toolsets=["file"], auto_approve=True)
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
        agent.client.get_toolsets = MagicMock(return_value=toolsets)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        agent.client.get_run = MagicMock(side_effect=AssertionError("fallback get_run must not be called"))
        captured = {}

        def fake_run_conversation(prompt, session_id=None, auto_approve=False, on_approval=None, **kwargs):
            captured["choice"] = on_approval("p-1", 1, ["once", "deny"], None)
            return {
                "final_response": "done",
                "session_id": "s-1",
                "run_id": "r-1",
                "status": "completed",
                "events": [],
            }

        agent.client.run_conversation = MagicMock(side_effect=fake_run_conversation)
        agent.run_conversation("test")
        self.assertEqual(captured["choice"], "deny")
        agent.client.get_run.assert_not_called()

    def test_reject_unenforceable_policy_before_submitting(self):
        toolsets = self._make_real_toolsets(file_enabled=False)
        agent = AIAgent(disabled_toolsets=["unknown_toolset"], auto_approve=True)
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
        agent.client.get_toolsets = MagicMock(return_value=toolsets)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        with self.assertRaises(ValueError):
            agent.run_conversation("test")
        agent.client.create_session.assert_not_called()

        agent2 = AIAgent(enabled_toolsets=["file"], auto_approve=True)
        agent2.client.get_capabilities = MagicMock(return_value={"approval_mode": "manual", "tool_policy_enforceable": True})
        agent2.client.get_toolsets = MagicMock(return_value=toolsets)
        agent2.client.create_session = MagicMock(return_value={"id": "s-1"})
        with self.assertRaises(ValueError):
            agent2.run_conversation("test")
        agent2.client.create_session.assert_not_called()


    def test_reject_model_override_and_use_gateway_model_in_trajectory(self):
        with self.assertRaises(ValueError) as cm:
            AIAgent(model="requested-model")
        self.assertIn("model", str(cm.exception).lower())

        traj_file = self.root / "gateway_model_traj.jsonl"
        agent = AIAgent(save_trajectories=True, trajectory_file=traj_file, auto_approve=True)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        agent.client.run_conversation = MagicMock(return_value={
            "final_response": "done",
            "session_id": "s-1",
            "run_id": "r-1",
            "model": "gateway-actual-model",
            "status": "completed",
            "events": [],
        })
        result = agent.run_conversation("Hello")
        self.assertEqual(result["model"], "gateway-actual-model")
        saved = json.loads(traj_file.read_text(encoding="utf-8").strip())
        self.assertEqual(saved["metadata"]["model"], "gateway-actual-model")


    def test_reject_restrictions_when_gateway_can_read_without_prompting(self):
        toolsets = self._make_real_toolsets()
        agent = AIAgent(disabled_toolsets=["file"], auto_approve=True)
        agent.client.get_capabilities = MagicMock(return_value={"approval_mode": "smart", "tool_policy_enforceable": False})
        agent.client.get_toolsets = MagicMock(return_value=toolsets)
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        agent.client.run_conversation = MagicMock(side_effect=AssertionError("must not start a run"))
        with self.assertRaises(ValueError) as cm:
            agent.run_conversation("read a file")
        self.assertIn("manual", str(cm.exception).lower())
        agent.client.create_session.assert_not_called()
        agent.client.run_conversation.assert_not_called()


    def test_restricted_agent_revalidates_approval_mode_on_every_turn(self):
        manual_caps = {"approval_mode": "manual", "tool_policy_enforceable": True}
        smart_caps = {"approval_mode": "smart", "tool_policy_enforceable": False}
        agent = AIAgent(disabled_toolsets=["file"], auto_approve=True)
        agent.client.get_capabilities = MagicMock(side_effect=[manual_caps, smart_caps])
        agent.client.get_toolsets = MagicMock(return_value=self._make_real_toolsets())
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        agent.client.run_conversation = MagicMock(return_value={
            "final_response": "done",
            "session_id": "s-1",
            "run_id": "r-1",
            "status": "completed",
            "events": [],
        })

        agent.run_conversation("first turn")
        self.assertEqual(agent.client.run_conversation.call_count, 1)
        with self.assertRaises(ValueError) as cm:
            agent.run_conversation("second turn")
        self.assertIn("manual", str(cm.exception).lower())
        self.assertEqual(agent.client.get_capabilities.call_count, 2)
        self.assertEqual(agent.client.run_conversation.call_count, 1)
        self.assertEqual(agent.client.create_session.call_count, 1)

    def test_restricted_agent_refreshes_catalog_membership_between_turns(self):
        manual_caps = {"approval_mode": "manual", "tool_policy_enforceable": True}
        first_catalog = [{
            "name": "file",
            "enabled": True,
            "tools": ["read_file"],
        }]
        second_catalog = [{
            "name": "file",
            "enabled": True,
            "tools": ["read_file", "write_file"],
        }]
        agent = AIAgent(enabled_toolsets=["file"], auto_approve=True)
        agent.client.get_capabilities = MagicMock(return_value=manual_caps)
        agent.client.get_toolsets = MagicMock(side_effect=[first_catalog, second_catalog])
        agent.client.create_session = MagicMock(return_value={"id": "s-1"})
        choices = []

        def fake_run_conversation(prompt, session_id=None, auto_approve=False, on_approval=None, **kwargs):
            tool_name = "read_file" if prompt == "first turn" else "write_file"
            choices.append(on_approval("p-1", 1, ["once", "deny"], tool_name))
            return {
                "final_response": "done",
                "session_id": "s-1",
                "run_id": "r-1",
                "status": "completed",
                "events": [],
            }

        agent.client.run_conversation = MagicMock(side_effect=fake_run_conversation)
        agent.run_conversation("first turn")
        agent.run_conversation("second turn")
        self.assertEqual(choices, ["once", "once"])
        self.assertEqual(agent.client.get_capabilities.call_count, 2)
        self.assertEqual(agent.client.get_toolsets.call_count, 2)


    def test_reject_max_iterations_override_before_starting_work(self):
        with self.assertRaises(ValueError) as cm:
            AIAgent(max_iterations=1)
        self.assertIn("max_iterations", str(cm.exception))



if __name__ == "__main__":
    unittest.main()
