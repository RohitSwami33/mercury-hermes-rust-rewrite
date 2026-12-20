"""AIAgent wrapper enforcing tool restrictions and validating options."""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from .client import MercuryClient
from .errors import MercuryApprovalRequired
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
        auto_approve: bool = False,
        trajectory_file: str | Path = "trajectory_samples.jsonl",
    ) -> None:
        # Enforce/reject unsupported options before starting work
        if skip_memory:
            raise ValueError("Mercury public session API does not support caller-supplied memory overrides (skip_memory)")
        if skip_context_files:
            raise ValueError("Mercury public session API does not support caller-supplied context file overrides (skip_context_files)")
        if ephemeral_system_prompt is not None:
            raise ValueError("Mercury public session API does not support caller-supplied system prompts (ephemeral_system_prompt)")

        self.model = model
        self.quiet_mode = quiet_mode
        self.enabled_toolsets = enabled_toolsets
        self.disabled_toolsets = disabled_toolsets
        self.save_trajectories = save_trajectories
        self.max_iterations = max_iterations
        self.auto_approve = auto_approve
        self.trajectory_file = Path(trajectory_file)

        self.client = MercuryClient(
            base_url=base_url,
            token=api_key,
            profile=profile,
            data_dir=data_dir,
        )
        self.current_session_id: str | None = None
        self._permitted_tools: set[str] | None = None

    def _resolve_permitted_tools(self) -> set[str]:
        """Validate and resolve permitted tools against the profile's configured toolsets."""
        if self._permitted_tools is not None:
            return self._permitted_tools

        try:
            profile_toolsets = {t["name"]: t.get("enabled", True) for t in self.client.get_toolsets()}
        except Exception:
            profile_toolsets = {}

        if self.enabled_toolsets is not None:
            for tool in self.enabled_toolsets:
                if tool in profile_toolsets and not profile_toolsets[tool]:
                    raise ValueError(f"Requested toolset '{tool}' is disabled on target profile")
            permitted = set(self.enabled_toolsets)
        else:
            permitted = {k for k, v in profile_toolsets.items() if v} if profile_toolsets else set()

        if self.disabled_toolsets is not None:
            permitted -= set(self.disabled_toolsets)

        self._permitted_tools = permitted
        return self._permitted_tools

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
        """Drive a full conversation turn with tool restrictions and trajectory capture."""
        if conversation_history:
            raise ValueError("Mercury public session API does not support caller-supplied conversation_history")
        if system_message:
            raise ValueError("Mercury public session API does not support caller-supplied system_message")
        if task_id:
            raise ValueError("Mercury public session API does not support caller-supplied task_id")

        permitted = self._resolve_permitted_tools()

        target_session = session_id or self.current_session_id
        if target_session is None:
            created = self.client.create_session()
            target_session = created.get("id") or created.get("session_id")
            self.current_session_id = target_session

        turn_run_id = ""

        def on_approval(request_id: str, gen: int, choices: list[str], tool_name: str | None = None) -> str:
            resolved_tool = tool_name
            if not resolved_tool:
                try:
                    poll = self.client.get_run(turn_run_id or request_id)
                    for ctrl in poll.get("pending_controls", []):
                        if ctrl.get("prompt_id") == request_id or ctrl.get("request_id") == request_id:
                            resolved_tool = ctrl.get("tool_name") or ctrl.get("tool") or ctrl.get("name")
                            break
                except Exception:
                    pass

            if resolved_tool:
                if self.disabled_toolsets and resolved_tool in self.disabled_toolsets:
                    return "deny"
                if self.enabled_toolsets is not None and resolved_tool not in permitted:
                    return "deny"

            if self.auto_approve:
                return "once"
            raise MercuryApprovalRequired(prompt_id=request_id, execution_generation=gen, choices=choices)

        # Bind run_id dynamically during start or polling if needed
        turn_result = self.client.run_conversation(
            prompt=user_message,
            session_id=target_session,
            auto_approve=self.auto_approve,
            on_approval=on_approval,
        )

        final_response = turn_result.get("final_response", "")
        events = turn_result.get("events", [])
        status = turn_result.get("status", "completed")

        messages: list[dict[str, Any]] = [
            {"role": "user", "content": user_message}
        ]

        for ev in events:
            if ev.event == "tool.started":
                tool_name = ev.data.get("tool") or ev.data.get("payload", {}).get("name", "unknown")
                args = ev.data.get("preview") or ev.data.get("arguments") or ev.data.get("payload", {}).get("arguments", "{}")
                call_id = ev.data.get("tool_id") or ev.data.get("call_id") or f"call_{len(messages)}"
                messages.append({
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [{
                        "id": str(call_id),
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
