"""ShareGPT trajectory building and normalization for batch workloads."""
from __future__ import annotations

import copy
from datetime import datetime, timezone
import json
from typing import Any


def build_trajectory(
    prompt_index: int,
    prompt: str,
    events: list[Any],
    terminal_state: dict[str, Any],
    metadata: dict[str, Any] | None = None,
    model: str = "",
) -> dict[str, Any]:
    """Build a ShareGPT-format trajectory dictionary from run events and outcome."""
    conversations: list[dict[str, Any]] = [
        {"from": "human", "value": prompt}
    ]

    toolsets_used: list[str] = []
    tool_stats: dict[str, dict[str, int]] = {}
    tool_error_counts: dict[str, int] = {}
    api_calls = 0

    pending_tool_call: dict[str, Any] | None = None

    for ev in events:
        event_type = getattr(ev, "event", "") or (ev.get("event") if isinstance(ev, dict) else "")
        data = getattr(ev, "data", {}) or (ev.get("data") if isinstance(ev, dict) else {})

        if event_type == "tool.started":
            api_calls += 1
            tool_name = data.get("tool") or data.get("payload", {}).get("name", "unknown")
            args = data.get("arguments") or data.get("payload", {}).get("arguments", "{}")
            call_id = data.get("call_id") or data.get("request_id") or f"call_{api_calls}"

            if tool_name not in toolsets_used:
                toolsets_used.append(tool_name)
            if tool_name not in tool_stats:
                tool_stats[tool_name] = {"count": 0, "success": 0, "failure": 0}
                tool_error_counts[tool_name] = 0
            tool_stats[tool_name]["count"] += 1

            pending_tool_call = {
                "id": call_id,
                "type": "function",
                "function": {"name": tool_name, "arguments": args if isinstance(args, str) else json.dumps(args)},
            }
            conversations.append({
                "from": "gpt",
                "value": data.get("text") or "Executing tool...",
                "tool_calls": [pending_tool_call],
            })

        elif event_type == "tool.completed":
            tool_name = data.get("tool") or data.get("payload", {}).get("name", "unknown")
            error = bool(data.get("error", False))
            preview = data.get("preview") or data.get("payload", {}).get("result", "")

            if tool_name not in tool_stats:
                tool_stats[tool_name] = {"count": 1, "success": 0, "failure": 0}
                tool_error_counts[tool_name] = 0

            if error:
                tool_stats[tool_name]["failure"] += 1
                tool_error_counts[tool_name] += 1
            else:
                tool_stats[tool_name]["success"] += 1

            conversations.append({
                "from": "tool",
                "value": str(preview),
            })
            pending_tool_call = None

    status = terminal_state.get("status", "unknown")
    completed = status == "completed"
    partial = status in ("interrupted", "stopping")
    final_text = terminal_state.get("output") or terminal_state.get("final_response", "")

    if completed or final_text:
        conversations.append({
            "from": "gpt",
            "value": str(final_text),
        })

    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    meta = {
        "batch_num": 0,
        "timestamp": now_iso,
        "model": model,
    }
    if metadata:
        meta.update(metadata)

    trajectory: dict[str, Any] = {
        "prompt_index": prompt_index,
        "conversations": conversations,
        "metadata": meta,
        "completed": completed,
        "partial": partial,
        "api_calls": max(1, api_calls),
        "toolsets_used": sorted(toolsets_used),
        "tool_stats": tool_stats,
        "tool_error_counts": tool_error_counts,
    }

    if not completed:
        err = terminal_state.get("error")
        if err is not None:
            trajectory["error"] = str(err)
        elif status in ("cancelled", "interrupted"):
            trajectory["error"] = f"Run was {status}"
        else:
            trajectory["error"] = f"Run ended with status: {status}"

    return trajectory


def normalize_trajectory(entry: dict[str, Any]) -> dict[str, Any]:
    """Return a normalized copy of trajectory entry with deterministic IDs and timestamps."""
    out = copy.deepcopy(entry)

    if "metadata" in out and isinstance(out["metadata"], dict):
        out["metadata"]["timestamp"] = "2026-01-01T00:00:00Z"

    call_counter = 0
    if "conversations" in out and isinstance(out["conversations"], list):
        for msg in out["conversations"]:
            if isinstance(msg, dict) and "tool_calls" in msg and isinstance(msg["tool_calls"], list):
                for call in msg["tool_calls"]:
                    if isinstance(call, dict) and "id" in call:
                        call["id"] = f"call_{call_counter}"
                        call_counter += 1

    return sort_keys_recursive(out)


def sort_keys_recursive(val: Any) -> Any:
    """Sort dictionary keys recursively for canonical JSON output."""
    if isinstance(val, dict):
        return {k: sort_keys_recursive(val[k]) for k in sorted(val.keys())}
    if isinstance(val, list):
        return [sort_keys_recursive(item) for item in val]
    return val
