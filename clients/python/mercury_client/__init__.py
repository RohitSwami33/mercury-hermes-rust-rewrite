"""Mercury Python SDK and batch runner over the native session API."""
from __future__ import annotations

from .agent import AIAgent
from .batch import BatchRunner
from .client import Event, MercuryClient
from .errors import (
    MercuryAPIError,
    MercuryApprovalRequired,
    MercuryClarificationRequired,
    MercuryConnectionError,
    MercuryError,
    MercuryTimeoutError,
)
from .trajectory import build_trajectory, normalize_trajectory

__version__ = "0.1.0"

__all__ = [
    "AIAgent",
    "BatchRunner",
    "Event",
    "MercuryAPIError",
    "MercuryApprovalRequired",
    "MercuryClarificationRequired",
    "MercuryClient",
    "MercuryConnectionError",
    "MercuryError",
    "MercuryTimeoutError",
    "build_trajectory",
    "normalize_trajectory",
]
