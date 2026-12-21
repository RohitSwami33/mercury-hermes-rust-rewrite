"""Error types for the Mercury Python client."""
from __future__ import annotations

from typing import Any


class MercuryError(Exception):
    """Base exception for all Mercury client errors."""


class MercuryAPIError(MercuryError):
    """Raised when the Mercury Gateway returns an API error response."""

    def __init__(
        self,
        status_code: int,
        reason: str = "",
        message: str = "",
        error_code: int = 0,
        data: Any = None,
    ) -> None:
        self.status_code = status_code
        self.reason = reason
        self.message = message
        self.error_code = error_code
        self.data = data
        detail = message or reason or f"HTTP {status_code}"
        super().__init__(f"Mercury API error ({status_code}): {detail}")


class MercuryRecoveryError(MercuryError):
    """Raised when durable batch state exists but cannot be read safely."""


class MercuryConnectionError(MercuryError):
    """Raised when connection to the Mercury Gateway fails."""


class MercuryTimeoutError(MercuryError):
    """Raised when an operation times out."""


class MercuryApprovalRequired(MercuryError):
    """Raised when a run pauses waiting for human or caller approval."""

    def __init__(
        self,
        prompt_id: str,
        execution_generation: int,
        choices: list[str] | None = None,
        payload: dict[str, Any] | None = None,
    ) -> None:
        self.prompt_id = prompt_id
        self.execution_generation = execution_generation
        self.choices = choices or ["once", "deny"]
        self.payload = payload or {}
        super().__init__(
            f"Approval required for prompt {prompt_id} (generation {execution_generation})"
        )


class MercuryClarificationRequired(MercuryError):
    """Raised when a run pauses waiting for caller clarification."""

    def __init__(
        self,
        request_id: str,
        execution_generation: int,
        question: str = "",
        payload: dict[str, Any] | None = None,
    ) -> None:
        self.request_id = request_id
        self.execution_generation = execution_generation
        self.question = question
        self.payload = payload or {}
        super().__init__(
            f"Clarification required for request {request_id} (generation {execution_generation}): {question}"
        )
