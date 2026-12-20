"""Mercury Python client for public session and live run APIs."""
from __future__ import annotations

from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import time
from typing import Any, Iterator
import urllib.error
import urllib.parse
import urllib.request

from .errors import (
    MercuryAPIError,
    MercuryApprovalRequired,
    MercuryClarificationRequired,
    MercuryConnectionError,
    MercuryTimeoutError,
)


@dataclass
class Event:
    """A Server-Sent Event frame received from the run event stream."""

    id: str
    event: str
    data: dict[str, Any] = field(default_factory=dict)


class MercuryClient:
    """Supported Python client for Mercury's public sessions, live runs, and discovery."""

    def __init__(
        self,
        base_url: str | None = None,
        token: str | None = None,
        profile: str | None = None,
        data_dir: str | Path | None = None,
        timeout: float = 30.0,
    ) -> None:
        self.profile = profile or os.environ.get("MERCURY_PROFILE")
        resolved_data_dir = None
        if data_dir is not None:
            resolved_data_dir = Path(data_dir)
        elif os.environ.get("MERCURY_DATA_DIR"):
            resolved_data_dir = Path(os.environ["MERCURY_DATA_DIR"])

        if token is None:
            token = os.environ.get("MERCURY_GATEWAY_TOKEN")
            if token is None and resolved_data_dir is not None:
                token_file = resolved_data_dir / "gateway.token"
                if token_file.is_file():
                    try:
                        token = token_file.read_text(encoding="utf-8").strip()
                    except OSError:
                        token = None

        if base_url is None:
            base_url = os.environ.get("MERCURY_GATEWAY_URL", "http://127.0.0.1:8080")

        self.base_url = base_url.rstrip("/")
        self.token = token
        self.data_dir = resolved_data_dir
        self.timeout = timeout

    def _url(self, path: str, extra_query: dict[str, str] | None = None) -> str:
        query: dict[str, str] = {}
        if self.profile:
            query["profile"] = self.profile
        if extra_query:
            query.update(extra_query)
        encoded = urllib.parse.urlencode(query) if query else ""
        url = f"{self.base_url}{path}"
        return f"{url}?{encoded}" if encoded else url

    def _headers(self, custom: dict[str, str] | None = None) -> dict[str, str]:
        headers = {
            "Accept": "application/json",
            "User-Agent": "mercury-client/0.1.0",
        }
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if custom:
            headers.update(custom)
        return headers

    def _request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        headers: dict[str, str] | None = None,
        query: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        url = self._url(path, query)
        data = None
        req_headers = self._headers(headers)
        if body is not None:
            data = json.dumps(body, separators=(",", ":")).encode("utf-8")
            req_headers["Content-Type"] = "application/json"

        request = urllib.request.Request(url, data=data, headers=req_headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                payload = response.read().decode("utf-8")
                if not payload:
                    return {}
                return json.loads(payload)
        except urllib.error.HTTPError as err:
            err_body = err.read().decode("utf-8", errors="replace")
            reason = err.reason
            message = ""
            error_code = err.code
            extra_data = None
            try:
                parsed = json.loads(err_body)
                if isinstance(parsed, dict):
                    err_info = parsed.get("error", parsed)
                    if isinstance(err_info, dict):
                        message = str(err_info.get("message", ""))
                        reason = str(err_info.get("data", {}).get("reason", reason))
                        error_code = int(err_info.get("code", error_code))
                        extra_data = err_info.get("data")
                    elif isinstance(err_info, str):
                        message = err_info
            except Exception:
                message = err_body
            raise MercuryAPIError(
                status_code=err.code,
                reason=reason,
                message=message,
                error_code=error_code,
                data=extra_data,
            ) from err
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            raise MercuryConnectionError(f"Failed to connect to Mercury Gateway at {url}: {err}") from err

    def create_session(
        self,
        title: str | None = None,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        """Create a new public API session."""
        headers = {}
        if idempotency_key is not None:
            headers["idempotency-key"] = idempotency_key
        payload: dict[str, Any] = {}
        if title is not None:
            payload["title"] = title
        return self._request("POST", "/api/sessions", body=payload, headers=headers)

    def get_session(self, session_id: str) -> dict[str, Any]:
        """Retrieve metadata for an existing public API session."""
        return self._request("GET", f"/api/sessions/{session_id}")

    def start_run(
        self,
        input: str,
        session_id: str | None = None,
        queued: bool = False,
        idempotency_key: str | None = None,
    ) -> dict[str, Any]:
        """Submit a prompt as an API run."""
        headers = {}
        if idempotency_key is not None:
            headers["Idempotency-Key"] = idempotency_key
        payload: dict[str, Any] = {
            "input": input,
            "queued": queued,
        }
        if session_id is not None:
            payload["session_id"] = session_id
        return self._request("POST", "/v1/runs", body=payload, headers=headers)

    def get_run(self, run_id: str) -> dict[str, Any]:
        """Poll the current status, receipt, output, error, and pending controls of a run."""
        return self._request("GET", f"/v1/runs/{run_id}")

    def stream_events(
        self,
        run_id: str,
        cursor: str | None = None,
    ) -> Iterator[Event]:
        """Stream server-sent events for a run until completion or disconnect."""
        headers = self._headers({"Accept": "text/event-stream"})
        if cursor is not None:
            headers["Last-Event-ID"] = cursor

        query: dict[str, str] = {}
        if cursor is not None:
            query["cursor"] = cursor
        url = self._url(f"/v1/runs/{run_id}/events", query if query else None)
        request = urllib.request.Request(url, headers=headers, method="GET")

        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                if response.status == 204:
                    return

                buffer = ""
                cur_id = ""
                cur_event = "message"
                cur_data_lines: list[str] = []

                while True:
                    line_bytes = response.readline()
                    if not line_bytes:
                        break
                    line = line_bytes.decode("utf-8", errors="replace")
                    stripped = line.rstrip("\r\n")

                    if not stripped:
                        if cur_data_lines:
                            data_str = "\n".join(cur_data_lines)
                            try:
                                data_obj = json.loads(data_str)
                            except Exception:
                                data_obj = {"raw": data_str}
                            yield Event(id=cur_id, event=cur_event, data=data_obj)
                            cur_data_lines = []
                            cur_event = "message"
                        continue

                    if stripped.startswith("id:"):
                        cur_id = stripped[3:].strip()
                    elif stripped.startswith("event:"):
                        cur_event = stripped[6:].strip()
                    elif stripped.startswith("data:"):
                        cur_data_lines.append(stripped[5:].strip())
                    elif stripped.startswith(":"):
                        continue  # SSE comment / keep-alive ping

                if cur_data_lines:
                    data_str = "\n".join(cur_data_lines)
                    try:
                        data_obj = json.loads(data_str)
                    except Exception:
                        data_obj = {"raw": data_str}
                    yield Event(id=cur_id, event=cur_event, data=data_obj)
        except urllib.error.HTTPError as err:
            if err.code == 204:
                return
            err_body = err.read().decode("utf-8", errors="replace")
            raise MercuryAPIError(status_code=err.code, message=err_body) from err
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            raise MercuryConnectionError(f"SSE stream connection failed: {err}") from err

    def stop_run(self, run_id: str) -> dict[str, Any]:
        """Cancel or interrupt a run."""
        return self._request("POST", f"/v1/runs/{run_id}/stop")

    def respond_approval(
        self,
        run_id: str,
        request_id: str,
        execution_generation: int,
        choice: str = "once",
    ) -> dict[str, Any]:
        """Settle a pending tool approval for a run."""
        payload = {
            "request_id": request_id,
            "execution_generation": execution_generation,
            "choice": choice,
        }
        return self._request("POST", f"/v1/runs/{run_id}/approval", body=payload)

    def respond_clarify(
        self,
        run_id: str,
        request_id: str,
        execution_generation: int,
        answer: str,
    ) -> dict[str, Any]:
        """Answer a pending clarification request for a run."""
        payload = {
            "request_id": request_id,
            "execution_generation": execution_generation,
            "answer": answer,
        }
        return self._request("POST", f"/v1/runs/{run_id}/clarify", body=payload)

    def get_capabilities(self) -> dict[str, Any]:
        """Discover profile capabilities."""
        return self._request("GET", "/v1/capabilities")

    def get_skills(self) -> list[dict[str, Any]]:
        """List enabled skills for the profile."""
        res = self._request("GET", "/v1/skills")
        if isinstance(res, list):
            return res
        return []

    def get_toolsets(self) -> list[dict[str, Any]]:
        """List configured toolsets and their enablement states."""
        res = self._request("GET", "/v1/toolsets")
        if isinstance(res, list):
            return res
        return []

    def chat(
        self,
        prompt: str,
        session_id: str | None = None,
        auto_approve: bool = False,
        queued: bool = False,
        timeout: float = 60.0,
    ) -> str:
        """Drive a turn to completion and return the final text response."""
        result = self.run_conversation(
            prompt,
            session_id=session_id,
            auto_approve=auto_approve,
            queued=queued,
            timeout=timeout,
        )
        return result.get("final_response", "")

    def run_conversation(
        self,
        prompt: str,
        session_id: str | None = None,
        auto_approve: bool = False,
        queued: bool = False,
        timeout: float = 60.0,
    ) -> dict[str, Any]:
        """Drive a conversation turn, handling streaming events and approvals."""
        start = self.start_run(prompt, session_id=session_id, queued=queued)
        run_id = start["run_id"]
        active_session = start.get("session_id", session_id)
        deadline = time.monotonic() + timeout

        events_collected: list[Event] = []
        last_cursor: str | None = None

        while time.monotonic() < deadline:
            poll = self.get_run(run_id)
            status = poll.get("status")

            if status in ("completed", "failed", "cancelled", "interrupted"):
                return {
                    "final_response": poll.get("output", ""),
                    "run_id": run_id,
                    "session_id": active_session,
                    "admission_id": start.get("admission_id"),
                    "status": status,
                    "receipt": poll.get("receipt"),
                    "error": poll.get("error"),
                    "events": events_collected,
                }

            if status == "waiting_for_approval":
                controls = poll.get("pending_controls", [])
                if controls:
                    ctrl = controls[0]
                    prompt_id = ctrl.get("prompt_id") or ctrl.get("request_id")
                    gen = ctrl.get("execution_generation", 0)
                    if auto_approve and prompt_id:
                        self.respond_approval(run_id, prompt_id, gen, choice="once")
                    else:
                        raise MercuryApprovalRequired(
                            prompt_id=str(prompt_id),
                            execution_generation=gen,
                            choices=ctrl.get("choices"),
                            payload=ctrl,
                        )

            if status == "waiting_for_clarification":
                controls = poll.get("pending_controls", [])
                if controls:
                    ctrl = controls[0]
                    req_id = ctrl.get("request_id")
                    gen = ctrl.get("execution_generation", 0)
                    raise MercuryClarificationRequired(
                        request_id=str(req_id),
                        execution_generation=gen,
                        question=ctrl.get("question", ""),
                        payload=ctrl,
                    )

            # Consume any new events via stream
            try:
                for event in self.stream_events(run_id, cursor=last_cursor):
                    events_collected.append(event)
                    if event.id:
                        last_cursor = event.id
                    if event.event in ("run.completed", "run.failed", "run.cancelled", "run.interrupted"):
                        break
            except MercuryConnectionError:
                pass  # Fall back to polling tick

            time.sleep(0.1)

        raise MercuryTimeoutError(f"Turn did not settle within {timeout}s")
