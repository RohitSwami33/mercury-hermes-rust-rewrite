"""Batch runner over Mercury's session API for dataset evaluation and training."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import time
from typing import Any

from .client import MercuryClient
from .errors import MercuryError
from .trajectory import build_trajectory, normalize_trajectory


class BatchRunner:
    """Manages batch execution, checkpointing, resumption and trajectory logging."""

    def __init__(
        self,
        dataset_file: str | Path,
        batch_size: int = 10,
        run_name: str = "default_run",
        model: str = "",
        max_turns: int = 10,
        num_workers: int = 1,
        resume: bool = False,
        output_dir: str | Path | None = None,
        base_url: str | None = None,
        token: str | None = None,
        profile: str | None = None,
        data_dir: str | Path | None = None,
        auto_approve: bool = True,
        normalize: bool = False,
        interrupt_after: int | None = None,
    ) -> None:
        self.dataset_file = Path(dataset_file)
        self.batch_size = max(1, batch_size)
        self.run_name = run_name
        self.model = model
        self.max_turns = max_turns
        self.num_workers = max(1, num_workers)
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

    def _load_checkpoint(self) -> tuple[set[int], set[str]]:
        completed_indices: set[int] = set()
        completed_hashes: set[str] = set()
        checkpoint_file = self.output_dir / "checkpoint.json"

        if checkpoint_file.is_file():
            try:
                data = json.loads(checkpoint_file.read_text(encoding="utf-8"))
                for idx in data.get("completed_indices", []):
                    completed_indices.add(int(idx))
                for h in data.get("completed_hashes", []):
                    completed_hashes.add(str(h))
            except Exception:
                pass

        # Also inspect existing batch files
        for batch_file in self.output_dir.glob("batch_*.jsonl"):
            try:
                with batch_file.open("r", encoding="utf-8") as stream:
                    for line in stream:
                        line = line.strip()
                        if not line:
                            continue
                        record = json.loads(line)
                        if record.get("completed"):
                            idx = record.get("prompt_index")
                            if idx is not None:
                                completed_indices.add(int(idx))
                            # Hash prompt if present in conversations
                            for c in record.get("conversations", []):
                                if c.get("from") == "human":
                                    completed_hashes.add(self._hash_prompt(c.get("value", "")))
            except Exception:
                pass

        return completed_indices, completed_hashes

    def _save_checkpoint(self, completed_indices: set[int], completed_hashes: set[str], total: int) -> None:
        checkpoint_file = self.output_dir / "checkpoint.json"
        data = {
            "completed_indices": sorted(completed_indices),
            "completed_hashes": sorted(completed_hashes),
            "total_samples": total,
            "updated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        }
        checkpoint_file.write_text(json.dumps(data, indent=2), encoding="utf-8")

    def run(self) -> dict[str, Any]:
        """Execute the batch run with checkpointing and trajectory output."""
        self.output_dir.mkdir(parents=True, exist_ok=True)
        dataset = self._read_dataset()
        total_samples = len(dataset)

        completed_indices: set[int] = set()
        completed_hashes: set[str] = set()

        if self.resume:
            completed_indices, completed_hashes = self._load_checkpoint()

        remaining = [
            item for item in dataset
            if item["_index"] not in completed_indices and item["_hash"] not in completed_hashes
        ]

        items_processed_this_run = 0
        interrupted = False

        # Group remaining into batches
        for b_idx in range(0, len(remaining), self.batch_size):
            batch = remaining[b_idx : b_idx + self.batch_size]
            batch_num = (len(completed_indices) // self.batch_size) + (b_idx // self.batch_size)
            batch_file = self.output_dir / f"batch_{batch_num}.jsonl"

            batch_results: list[dict[str, Any]] = []

            for item in batch:
                if self.interrupt_after is not None and items_processed_this_run >= self.interrupt_after:
                    interrupted = True
                    break

                prompt_idx = item["_index"]
                prompt_text = item.get("prompt", "")

                try:
                    turn = self.client.run_conversation(
                        prompt=prompt_text,
                        auto_approve=self.auto_approve,
                    )
                    status = turn.get("status", "completed")
                except MercuryError as exc:
                    turn = {
                        "status": "failed",
                        "error": str(exc),
                        "events": [],
                        "output": "",
                    }
                    status = "failed"
                except Exception as exc:
                    turn = {
                        "status": "failed",
                        "error": f"Unexpected client exception: {exc}",
                        "events": [],
                        "output": "",
                    }
                    status = "failed"

                traj = build_trajectory(
                    prompt_index=prompt_idx,
                    prompt=prompt_text,
                    events=turn.get("events", []),
                    terminal_state=turn,
                    metadata={"batch_num": batch_num},
                    model=self.model,
                )

                batch_results.append(traj)
                items_processed_this_run += 1

                if status == "completed":
                    completed_indices.add(prompt_idx)
                    completed_hashes.add(item["_hash"])

            if batch_results:
                with batch_file.open("a", encoding="utf-8") as stream:
                    for entry in batch_results:
                        stream.write(json.dumps(entry, separators=(",", ":")) + "\n")

            self._save_checkpoint(completed_indices, completed_hashes, total_samples)

            if interrupted:
                break

        # Final merge across all batch files
        return self._merge_results(total_samples, interrupted=interrupted)

    def _merge_results(self, total_samples: int, interrupted: bool = False) -> dict[str, Any]:
        seen_indices: set[int] = set()
        trajectories: list[dict[str, Any]] = []

        total_tool_stats: dict[str, dict[str, int]] = {}
        total_tool_errors: dict[str, int] = {}
        completed_count = 0
        failed_count = 0

        # Scan all batch files in sorted order
        batch_files = sorted(self.output_dir.glob("batch_*.jsonl"))
        for bf in batch_files:
            with bf.open("r", encoding="utf-8") as stream:
                for line in stream:
                    line = line.strip()
                    if not line:
                        continue
                    entry = json.loads(line)
                    idx = entry.get("prompt_index")

                    # Deduplicate completed entries: each index retained exactly once
                    if idx in seen_indices:
                        continue
                    seen_indices.add(idx)

                    if self.normalize:
                        entry = normalize_trajectory(entry)

                    trajectories.append(entry)

                    if entry.get("completed"):
                        completed_count += 1
                    else:
                        failed_count += 1

                    for tool, stats in entry.get("tool_stats", {}).items():
                        if tool not in total_tool_stats:
                            total_tool_stats[tool] = {"count": 0, "success": 0, "failure": 0}
                        total_tool_stats[tool]["count"] += stats.get("count", 0)
                        total_tool_stats[tool]["success"] += stats.get("success", 0)
                        total_tool_stats[tool]["failure"] += stats.get("failure", 0)

                    for tool, err_cnt in entry.get("tool_error_counts", {}).items():
                        total_tool_errors[tool] = total_tool_errors.get(tool, 0) + err_cnt

        trajectories.sort(key=lambda t: t.get("prompt_index", 0))

        # Write merged trajectories.jsonl
        final_file = self.output_dir / "trajectories.jsonl"
        with final_file.open("w", encoding="utf-8") as stream:
            for entry in trajectories:
                stream.write(json.dumps(entry, separators=(",", ":")) + "\n")

        stats_summary = {
            "total_samples": total_samples,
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
    parser.add_argument("--model", default="", help="Model name or override")
    parser.add_argument("--max_turns", type=int, default=10, help="Max turns per turn")
    parser.add_argument("--num_workers", type=int, default=1, help="Parallel worker concurrency")
    parser.add_argument("--resume", action="store_true", help="Resume from existing checkpoint")
    parser.add_argument("--output_dir", default=None, help="Directory for batch outputs")
    parser.add_argument("--base_url", default=None, help="Mercury gateway base URL")
    parser.add_argument("--token", default=None, help="Mercury gateway auth token")
    parser.add_argument("--profile", default=None, help="Mercury profile name")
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
        normalize=args.normalize,
    )
    result = runner.run()
    print(json.dumps(result, indent=2))
    return 0 if result.get("failed_count", 0) == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
