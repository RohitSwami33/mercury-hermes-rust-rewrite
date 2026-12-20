"""AIAgent wrapper compatible with the Hermes Agent Python workloads guide."""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from .client import MercuryClient
from .trajectory import build_trajectory


class AIAgent:
    """Embedded agent interface over Mercury's native session API."""

    def __init__(
        self,
        model: str = "",
        quiet_mode: bool = False,
        enabled_toolsets: list[str] | None = None,
        disabled_toolsets: list[str] | None = None,
        save_trajectories: bool = False,
        ephemeral_system_prompt: str | None = None,
        max_iterations: int = 500,
        skip_context_files: bool = False,
        skip_memory: bool = False,
        api_key: str | None = None,
        base_url: str | None = None,
        profile: str | None = None,
        data_dir: str | Path | None = None,
        auto_approve: bool = True,
        trajectory_file: str | Path = "trajectory_samples.jsonl",
    ) -> None:
        self.model = model
        self.quiet_mode = quiet_mode
        self.enabled_toolsets = enabled_toolsets
        self.disabled_toolsets = disabled_toolsets
        self.save_trajectories = save_trajectories
        self.ephemeral_system_prompt = ephemeral_system_prompt
        self.max_iterations = max_iterations
        self.skip_context_files = skip_context_files
        self.skip_memory = skip_memory
        self.auto_approve = auto_approve
        self.trajectory_file = Path(trajectory_file)

        self.client = MercuryClient(
            base_url=base_url,
            token=api_key,
            profile=profile,
            data_dir=data_dir,
        )
        self.current_session_id: str | None = None

    def chat(self, message: str) -> str:
        """Send a message and return the assistant's final text reply."""
        res = self.run_conversation(message)
        return res.get("final_response", "")

    def run_conversation(
        self,
        user_message: str,
        session_id: str | None = None,
        conversation_history: list[dict[str, Any]] | None = None,
        system_message: str | None = None,
        task_id: str | None = None,
    ) -> dict[str, Any]:
        """Drive a full conversation turn with messages and trajectory capture."""
        target_session = session_id or self.current_session_id
        if target_session is None:
            created = self.client.create_session()
            target_session = created.get("id") or created.get("session_id")
            self.current_session_id = target_session

        turn_result = self.client.run_conversation(
            prompt=user_message,
            session_id=target_session,
            auto_approve=self.auto_approve,
        )

        final_response = turn_result.get("final_response", "")
        events = turn_result.get("events", [])
        status = turn_result.get("status", "completed")

        messages: list[dict[str, Any]] = []
        if conversation_history:
            messages.extend(conversation_history)

        prompt_text = user_message
        if system_message:
            messages.append({"role": "system", "content": system_message})

        messages.append({"role": "user", "content": prompt_text})

        # Reconstruct tool calls and assistant turns from events
        for ev in events:
            if ev.event == "tool.started":
                tool_name = ev.data.get("tool") or ev.data.get("payload", {}).get("name", "unknown")
                args = ev.data.get("arguments") or ev.data.get("payload", {}).get("arguments", "{}")
                messages.append({
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [{
                        "id": ev.data.get("call_id", f"call_{len(messages)}"),
                        "type": "function",
                        "function": {"name": tool_name, "arguments": args},
                    }],
                })
            elif ev.event == "tool.completed":
                tool_name = ev.data.get("tool") or ev.data.get("payload", {}).get("name", "unknown")
                preview = ev.data.get("preview") or ev.data.get("payload", {}).get("result", "")
                messages.append({
                    "role": "tool",
                    "name": tool_name,
                    "content": preview,
                })

        messages.append({"role": "assistant", "content": final_response})

        if self.save_trajectories:
            trajectory = build_trajectory(
                prompt_index=0,
                prompt=user_message,
                events=events,
                terminal_state=turn_result,
                model=self.model,
            )
            with self.trajectory_file.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(trajectory, separators=(",", ":")) + "\n")

        return {
            "final_response": final_response,
            "messages": messages,
            "session_id": target_session,
            "run_id": turn_result.get("run_id"),
            "status": status,
            "error": turn_result.get("error"),
        }
