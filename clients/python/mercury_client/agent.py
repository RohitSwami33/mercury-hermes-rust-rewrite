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
        max_iterations: int | None = None,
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
        if model:
            raise ValueError("Mercury public session API does not support caller-supplied model overrides (model); configure the model on the target profile")
        if max_iterations is not None:
            raise ValueError("Mercury public session API does not support caller-supplied iteration bounds (max_iterations); configure limits on the target profile")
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
        self.max_iterations = None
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
        self._denied_tools: set[str] = set()
        self._has_tool_policy = enabled_toolsets is not None or disabled_toolsets is not None

    def _resolve_permitted_tools(self) -> set[str]:
        """Revalidate and resolve tool/toolset restrictions against the gateway catalog."""
        if not self._has_tool_policy:
            self._permitted_tools = set()
            self._denied_tools = set()
            return self._permitted_tools

        # Never reuse a prior turn's decision: approval mode or catalog membership may have changed.
        self._permitted_tools = None
        self._denied_tools = set()

        try:
            capabilities = self.client.get_capabilities()
        except Exception as exc:
            raise ValueError(
                "Cannot verify that this gateway enforces tool restrictions; refusing to start a run"
            ) from exc
        enforceable = isinstance(capabilities, dict) and (
            capabilities.get("tool_policy_enforceable") is True
            or capabilities.get("approval_mode") == "manual"
        )
        if not enforceable:
            mode = capabilities.get("approval_mode") if isinstance(capabilities, dict) else None
            raise ValueError(
                "Tool restrictions require a gateway profile in manual approval mode; "
                f"this gateway reports approval_mode={mode!r} and cannot enforce per-run restrictions"
            )

        try:
            rows = self.client.get_toolsets()
        except Exception as exc:
            raise ValueError("Cannot verify tool restrictions because the gateway toolsets could not be loaded") from exc

        groups: dict[str, dict[str, Any]] = {}
        all_tools: set[str] = set()
        for row in rows:
            if not isinstance(row, dict):
                continue
            name = row.get("name")
            if not isinstance(name, str) or not name:
                continue
            raw_tools = row.get("tools")
            if isinstance(raw_tools, list):
                tools = {str(tool) for tool in raw_tools if isinstance(tool, str) and tool}
            else:
                tools = set()
            if not tools:
                tools = {name}
            groups[name] = {"enabled": bool(row.get("enabled", True)), "tools": tools}
            all_tools |= tools

        known_names = set(groups) | all_tools
        tool_groups: dict[str, list[str]] = {}
        for group_name, info in groups.items():
            for tool in info["tools"]:
                tool_groups.setdefault(tool, []).append(group_name)

        for policy_name, entries in (
            ("enabled_toolsets", self.enabled_toolsets),
            ("disabled_toolsets", self.disabled_toolsets),
        ):
            for entry in entries or []:
                if entry not in known_names:
                    raise ValueError(
                        f"{policy_name} entry '{entry}' is not a tool or toolset exposed by this gateway"
                    )

        if self.enabled_toolsets is not None:
            permitted: set[str] = set()
            for entry in self.enabled_toolsets:
                if entry in groups:
                    if not groups[entry]["enabled"]:
                        raise ValueError(f"Requested toolset '{entry}' is disabled on target profile")
                    permitted |= groups[entry]["tools"]
                else:
                    owning_groups = tool_groups.get(entry, [])
                    if owning_groups and not any(groups[group]["enabled"] for group in owning_groups):
                        raise ValueError(f"Requested tool '{entry}' belongs to a disabled toolset on target profile")
                    permitted.add(entry)
        else:
            permitted = set()
            for info in groups.values():
                if info["enabled"]:
                    permitted |= info["tools"]

        denied: set[str] = set()
        for entry in self.disabled_toolsets or []:
            if entry in groups:
                denied |= groups[entry]["tools"]
            else:
                denied.add(entry)

        permitted -= denied
        self._denied_tools = denied
        self._permitted_tools = permitted
        return self._permitted_tools

    def _tool_allowed(self, tool_name: str) -> bool:
        if self._has_tool_policy:
            return tool_name in self._permitted_tools and tool_name not in self._denied_tools
        return True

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

        self._resolve_permitted_tools()

        target_session = session_id or self.current_session_id
        if target_session is None:
            created = self.client.create_session()
            target_session = created.get("id") or created.get("session_id")
            self.current_session_id = target_session

        def on_approval(request_id: str, gen: int, choices: list[str], tool_name: str | None = None) -> str:
            if tool_name:
                if not self._tool_allowed(tool_name):
                    return "deny"
            elif self._has_tool_policy:
                # Never fall through to auto-approval when a restricted tool's identity is unresolved.
                return "deny"

            if self.auto_approve:
                return "once"
            raise MercuryApprovalRequired(prompt_id=request_id, execution_generation=gen, choices=choices)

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
                model=str(turn_result.get("model") or ""),
            )
            with self.trajectory_file.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(trajectory, separators=(",", ":")) + "\n")

        return {
            "final_response": final_response,
            "messages": messages,
            "session_id": target_session,
            "run_id": turn_result.get("run_id"),
            "model": turn_result.get("model"),
            "status": status,
            "error": turn_result.get("error"),
        }
