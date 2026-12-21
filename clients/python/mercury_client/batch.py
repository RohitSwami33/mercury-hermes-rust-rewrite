"""Batch runner over Mercury's session API for dataset evaluation and training."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import uuid
from typing import Any

from .client import MercuryClient
from .errors import MercuryError, MercuryRecoveryError
from .trajectory import build_trajectory, normalize_trajectory


class BatchRunner:
    """Manages batch execution, checkpointing, resumption and trajectory logging."""

    def __init__(
        self,
        dataset_file: str | Path,
        batch_size: int = 10,
        run_name: str = "default_run",
        model: str = "",
        max_turns: int | None = None,
        num_workers: int | None = None,
        resume: bool = False,
        output_dir: str | Path | None = None,
        base_url: str | None = None,
        token: str | None = None,
        profile: str | None = None,
        data_dir: str | Path | None = None,
        auto_approve: bool = False,
        normalize: bool = False,
        interrupt_after: int | None = None,
    ) -> None:
        if model:
            raise ValueError("Mercury public session API does not support caller-supplied model overrides (model); configure the model on the target profile")
        if max_turns is not None:
            raise ValueError("Mercury public session API does not support caller-supplied turn bounds (max_turns); configure limits on the target profile")
        if num_workers is not None:
            raise ValueError("Mercury public session API does not support caller-supplied worker overrides (num_workers); parallel batch workers are not supported")
        self.dataset_file = Path(dataset_file)
        self.batch_size = max(1, batch_size)
        self.run_name = run_name
        self.model = model
        self.max_turns = None
        self.num_workers = 1
        self.resume = resume
        self.output_dir = Path(output_dir) if output_dir else Path(f"data/{run_name}")
        self.auto_approve = auto_approve
        self.normalize = normalize
        self.interrupt_after = interrupt_after

        self.client = MercuryClient(
            base_url=base_url,
            token=token,
            profile=profile,
            data_dir=data_dir,
        )
        self.admitted_runs: dict[str, dict[str, Any]] = {}
        self.batch_id: str | None = None

    def _hash_prompt(self, text: str) -> str:
        return hashlib.sha256(text.encode("utf-8")).hexdigest()

    def _read_dataset(self) -> list[dict[str, Any]]:
        entries: list[dict[str, Any]] = []
        if not self.dataset_file.is_file():
            raise FileNotFoundError(f"Dataset file not found: {self.dataset_file}")

        with self.dataset_file.open("r", encoding="utf-8") as stream:
            for idx, line in enumerate(stream):
                line = line.strip()
                if not line:
                    continue
                data = json.loads(line)
                if isinstance(data, str):
                    data = {"prompt": data}
                data["_index"] = idx
                data["_hash"] = self._hash_prompt(data.get("prompt", ""))
                entries.append(data)
        return entries

    def _extract_prompt_hash(self, record: dict[str, Any]) -> str:
        if "_hash" in record:
            return record["_hash"]
        for c in record.get("conversations", []):
            if c.get("from") == "human":
                return self._hash_prompt(c.get("value", ""))
        return ""

    def _load_state(self, dataset: list[dict[str, Any]]) -> tuple[set[str], dict[int, list[dict[str, Any]]]]:
        """Load past records and compute completed row keys matching row index AND prompt content."""
        checkpoint_file = self.output_dir / "checkpoint.json"
        if checkpoint_file.is_file():
            try:
                ckpt = json.loads(checkpoint_file.read_text(encoding="utf-8"))
                if not isinstance(ckpt, dict):
                    raise ValueError("checkpoint must contain a JSON object")
            except Exception as exc:
                raise MercuryRecoveryError(
                    f"Cannot recover unreadable batch checkpoint at {checkpoint_file}: {exc}"
                ) from exc
            if "token" in ckpt:
                # Migrate legacy checkpoints that previously serialized credentials.
                ckpt.pop("token", None)
                self._write_json_atomic(checkpoint_file, ckpt)
            stored_batch_id = ckpt.get("batch_id")
            if isinstance(stored_batch_id, str) and stored_batch_id:
                self.batch_id = stored_batch_id
            admitted = ckpt.get("admitted_runs", {})
            self.admitted_runs = admitted if isinstance(admitted, dict) else {}
            if self.client.base_url == "http://127.0.0.1:8080" and ckpt.get("base_url"):
                self.client.base_url = ckpt["base_url"]

        records_by_row: dict[int, list[dict[str, Any]]] = {}
        for batch_file in sorted(self.output_dir.glob("batch_*.jsonl")):
            try:
                with batch_file.open("r", encoding="utf-8") as stream:
                    for line in stream:
                        line = line.strip()
                        if not line:
                            continue
                        record = json.loads(line)
                        idx = record.get("prompt_index")
                        if idx is not None:
                            idx = int(idx)
                            records_by_row.setdefault(idx, []).append(record)
            except Exception:
                pass

        completed_keys: set[str] = set()
        for item in dataset:
            row_idx = item["_index"]
            row_hash = item["_hash"]
            row_key = f"{row_idx}:{row_hash}"
            attempts = records_by_row.get(row_idx, [])
            # If any attempt for this exact row and prompt content succeeded, it is complete
            for att in attempts:
                if att.get("completed") is True and self._extract_prompt_hash(att) == row_hash:
                    completed_keys.add(row_key)
                    break

        return completed_keys, records_by_row

    def _attempt_key(self, row_key: str, attempt: int) -> str:
        return f"mercury-batch-{self.batch_id}-{row_key}-attempt-{attempt}"

    @staticmethod
    def _write_json_atomic(path: Path, data: dict[str, Any]) -> None:
        fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
        tmp_path = Path(tmp_name)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as stream:
                stream.write(json.dumps(data, indent=2))
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(tmp_path, path)
        except Exception:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
            raise

    def _save_checkpoint(self, completed_keys: set[str], total: int) -> None:
        checkpoint_file = self.output_dir / "checkpoint.json"
        data = {
            "batch_id": self.batch_id,
            "completed_row_keys": sorted(completed_keys),
            "admitted_runs": self.admitted_runs,
            "base_url": self.client.base_url,
            "total_samples": total,
            "updated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        }
        self._write_json_atomic(checkpoint_file, data)

    def run(self) -> dict[str, Any]:
        """Execute the batch run with checkpointing and trajectory output."""
        self.output_dir.mkdir(parents=True, exist_ok=True)
        dataset = self._read_dataset()
        total_samples = len(dataset)

        completed_keys: set[str] = set()
        records_by_row: dict[int, list[dict[str, Any]]] = {}

        if self.resume:
            completed_keys, records_by_row = self._load_state(dataset)

        if not self.batch_id:
            self.batch_id = uuid.uuid4().hex

        if not self.client.token:
            raise MercuryError("Authentication token is required for batch runner execution; pass token or set MERCURY_GATEWAY_TOKEN")

        # Filter items: match row and prompt together
        remaining = [
            item for item in dataset
            if f"{item['_index']}:{item['_hash']}" not in completed_keys
        ]

        items_processed_this_run = 0
        interrupted = False

        existing_batch_files = list(self.output_dir.glob("batch_*.jsonl"))
        batch_counter = len(existing_batch_files)

        for b_idx in range(0, len(remaining), self.batch_size):
            batch = remaining[b_idx : b_idx + self.batch_size]
            batch_file = self.output_dir / f"batch_{batch_counter}.jsonl"
            batch_counter += 1

            batch_results: list[dict[str, Any]] = []

            for item in batch:
                if self.interrupt_after is not None and items_processed_this_run >= self.interrupt_after:
                    interrupted = True
                    break

                prompt_idx = item["_index"]
                prompt_text = item.get("prompt", "")
                prompt_hash = item["_hash"]
                row_key = f"{prompt_idx}:{prompt_hash}"

                # Persist durable batch identity, attempt number and idempotency key.
                admitted = dict(self.admitted_runs.get(row_key, {}))
                if admitted and "terminal" not in admitted and "uncertain" not in admitted:
                    # Migrate legacy checkpoints: infer terminal outcome from recorded attempts.
                    matching_attempts = [
                        att for att in records_by_row.get(prompt_idx, [])
                        if self._extract_prompt_hash(att) == prompt_hash
                    ]
                    if matching_attempts:
                        last_attempt = matching_attempts[-1]
                        admitted["status"] = "completed" if last_attempt.get("completed") else "failed"
                        admitted["terminal"] = True
                if admitted.get("terminal") is True and admitted.get("status") != "completed":
                    # A confirmed non-success outcome is terminal in the idempotency ledger:
                    # an explicit retry starts a fresh attempt under a new key.
                    admitted = {
                        "attempt": int(admitted.get("attempt", 0)) + 1,
                        "terminal": False,
                        "uncertain": False,
                        "status": "pending",
                    }
                elif not admitted:
                    admitted = {
                        "attempt": 0,
                        "terminal": False,
                        "uncertain": False,
                        "status": "pending",
                    }
                else:
                    admitted.setdefault("attempt", 0)
                    admitted.setdefault("terminal", False)
                    admitted.setdefault("uncertain", False)
                if not admitted.get("idempotency_key"):
                    admitted["idempotency_key"] = self._attempt_key(row_key, int(admitted.get("attempt", 0)))
                self.admitted_runs[row_key] = admitted
                self._save_checkpoint(completed_keys, total_samples)

                try:
                    turn = self.client.run_conversation(
                        prompt=prompt_text,
                        auto_approve=self.auto_approve,
                        idempotency_key=admitted["idempotency_key"],
                    )
                    status = turn.get("status", "completed")
                    admitted["run_id"] = turn.get("run_id")
                    admitted["session_id"] = turn.get("session_id")
                    admitted["admission_id"] = turn.get("admission_id")
                    admitted["status"] = status
                    admitted["terminal"] = status in ("completed", "failed", "cancelled")
                    admitted["uncertain"] = status in ("interrupted", "parked")
                    self.admitted_runs[row_key] = admitted
                except MercuryError as exc:
                    # Outcome is uncertain: keep the same attempt key so resume can
                    # recover or replay the admitted run instead of duplicating it.
                    admitted["status"] = "uncertain"
                    admitted["terminal"] = False
                    admitted["uncertain"] = True
                    self.admitted_runs[row_key] = admitted
                    turn = {
                        "status": "failed",
                        "error": str(exc),
                        "events": [],
                        "output": "",
                    }
                    status = "failed"
                except Exception as exc:
                    admitted["status"] = "uncertain"
                    admitted["terminal"] = False
                    admitted["uncertain"] = True
                    self.admitted_runs[row_key] = admitted
                    turn = {
                        "status": "failed",
                        "error": f"Unexpected client exception: {exc}",
                        "events": [],
                        "output": "",
                    }
                    status = "failed"

                self._save_checkpoint(completed_keys, total_samples)

                traj = build_trajectory(
                    prompt_index=prompt_idx,
                    prompt=prompt_text,
                    events=turn.get("events", []),
                    terminal_state=turn,
                    metadata={"batch_num": batch_counter - 1},
                    model=str(turn.get("model") or ""),
                )
                traj["_hash"] = prompt_hash

                batch_results.append(traj)
                records_by_row.setdefault(prompt_idx, []).append(traj)
                items_processed_this_run += 1

                if status == "completed":
                    completed_keys.add(row_key)

            if batch_results:
                with batch_file.open("a", encoding="utf-8") as stream:
                    for entry in batch_results:
                        stream.write(json.dumps(entry, separators=(",", ":")) + "\n")

            self._save_checkpoint(completed_keys, total_samples)

            if interrupted:
                break

        return self._merge_results(dataset, records_by_row, interrupted=interrupted)

    def _merge_results(
        self,
        dataset: list[dict[str, Any]],
        records_by_row: dict[int, list[dict[str, Any]]],
        interrupted: bool = False,
    ) -> dict[str, Any]:
        """Merge attempts, keeping successful retries over prior failures for each row."""
        trajectories: list[dict[str, Any]] = []
        total_tool_stats: dict[str, dict[str, int]] = {}
        total_tool_errors: dict[str, int] = {}
        completed_count = 0
        failed_count = 0

        # Scan all existing batch files if records_by_row is empty
        if not records_by_row:
            for bf in sorted(self.output_dir.glob("batch_*.jsonl")):
                with bf.open("r", encoding="utf-8") as stream:
                    for line in stream:
                        line = line.strip()
                        if not line:
                            continue
                        record = json.loads(line)
                        idx = record.get("prompt_index")
                        if idx is not None:
                            records_by_row.setdefault(int(idx), []).append(record)

        # For every item in the current dataset, find the best attempt matching row and prompt
        for item in dataset:
            row_idx = item["_index"]
            row_hash = item["_hash"]
            attempts = records_by_row.get(row_idx, [])
            matching = [att for att in attempts if self._extract_prompt_hash(att) == row_hash]
            if not matching:
                continue

            # Prioritize successful attempt over failed attempts
            best = next((att for att in matching if att.get("completed")), matching[-1])

            out_entry = dict(best)
            out_entry.pop("_hash", None)

            if self.normalize:
                out_entry = normalize_trajectory(out_entry)

            trajectories.append(out_entry)

            if out_entry.get("completed"):
                completed_count += 1
            else:
                failed_count += 1

            for tool, stats in out_entry.get("tool_stats", {}).items():
                if tool not in total_tool_stats:
                    total_tool_stats[tool] = {"count": 0, "success": 0, "failure": 0}
                total_tool_stats[tool]["count"] += stats.get("count", 0)
                total_tool_stats[tool]["success"] += stats.get("success", 0)
                total_tool_stats[tool]["failure"] += stats.get("failure", 0)

            for tool, err_cnt in out_entry.get("tool_error_counts", {}).items():
                total_tool_errors[tool] = total_tool_errors.get(tool, 0) + err_cnt

        trajectories.sort(key=lambda t: t.get("prompt_index", 0))

        # Write combined deduplicated trajectories.jsonl
        final_file = self.output_dir / "trajectories.jsonl"
        with final_file.open("w", encoding="utf-8") as stream:
            for entry in trajectories:
                stream.write(json.dumps(entry, separators=(",", ":")) + "\n")

        stats_summary = {
            "total_samples": len(dataset),
            "processed_count": len(trajectories),
            "completed_count": completed_count,
            "failed_count": failed_count,
            "interrupted": interrupted,
            "tool_stats": total_tool_stats,
            "tool_error_counts": total_tool_errors,
        }

        stats_file = self.output_dir / "statistics.json"
        stats_file.write_text(json.dumps(stats_summary, indent=2), encoding="utf-8")

        return stats_summary


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Mercury batch processing and trajectory generation runner.")
    parser.add_argument("--dataset_file", required=True, help="Path to JSONL dataset of prompts")
    parser.add_argument("--batch_size", type=int, default=10, help="Number of prompts per batch")
    parser.add_argument("--run_name", default="default_run", help="Run name identifier")
    parser.add_argument("--model", default="", help="Unsupported by the public API; must be omitted")
    parser.add_argument("--max_turns", type=int, default=None, help="Unsupported override; omit (profile controls turn limits)")
    parser.add_argument("--num_workers", type=int, default=None, help="Unsupported override; omit (parallel workers are not supported)")
    parser.add_argument("--resume", action="store_true", help="Resume from existing checkpoint")
    parser.add_argument("--output_dir", default=None, help="Directory for batch outputs")
    parser.add_argument("--base_url", default=None, help="Mercury gateway base URL")
    parser.add_argument("--token", default=None, help="Mercury gateway auth token")
    parser.add_argument("--profile", default=None, help="Mercury profile name")
    parser.add_argument("--auto_approve", action="store_true", help="Explicitly opt into auto-approval of tool requests")
    parser.add_argument("--normalize", action="store_true", help="Normalize timestamps and IDs")

    args = parser.parse_args(argv)

    runner = BatchRunner(
        dataset_file=args.dataset_file,
        batch_size=args.batch_size,
        run_name=args.run_name,
        model=args.model,
        max_turns=args.max_turns,
        num_workers=args.num_workers,
        resume=args.resume,
        output_dir=args.output_dir,
        base_url=args.base_url,
        token=args.token,
        profile=args.profile,
        auto_approve=args.auto_approve,
        normalize=args.normalize,
    )
    result = runner.run()
    print(json.dumps(result, indent=2))
    return 0 if result.get("failed_count", 0) == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
