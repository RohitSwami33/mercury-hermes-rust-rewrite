# Mercury Python SDK and Batch Runner

A supported Python SDK and resumable batch runner for Mercury's native session and live run APIs (`/v1/runs`, `/api/sessions`).

The SDK is designed as a standalone client that connects to the Mercury Gateway over HTTP and Server-Sent Events (SSE). It requires no binary compilation and no heavy third-party dependencies, relying solely on Python 3's standard library.

---

## Installation

Install directly from the repository:

```bash
pip install clients/python
```

Or install in editable mode for local development:

```bash
cd clients/python
pip install -e .
```

---

## Quickstart

### Basic Chat with `MercuryClient`

```python
from mercury_client import MercuryClient

# Auto-discovers gateway URL and token from environment:
# MERCURY_GATEWAY_URL (defaults to http://127.0.0.1:8080)
# MERCURY_GATEWAY_TOKEN (or gateway.token in profile)
client = MercuryClient()

# Drive a turn to completion
response = client.chat("What is the capital of France?")
print(response)
```

### Full Conversation Control

```python
from mercury_client import MercuryClient

client = MercuryClient()

# Create a scoped public session
session = client.create_session(title="Research Assistant")
session_id = session["id"]

# Run a prompt within the session
result = client.run_conversation(
    prompt="Explain quicksort in Python",
    session_id=session_id,
    auto_approve=True,
)

print(result["final_response"])
print("Run ID:", result["run_id"])
print("Status:", result["status"])
```

### Streaming Events and Manual Approvals

Mercury streams live execution events via Server-Sent Events (`GET /v1/runs/{run_id}/events`):

```python
from mercury_client import MercuryClient

client = MercuryClient()
run = client.start_run("Read the clock")
run_id = run["run_id"]

for event in client.stream_events(run_id):
    print(f"[{event.event}]", event.data)
    if event.event == "approval.request":
        prompt_id = event.data["request_id"]
        generation = event.data["execution_generation"]
        # Settle the tool approval
        client.respond_approval(run_id, prompt_id, generation, choice="once")
    elif event.event in ("run.completed", "run.cancelled", "run.failed"):
        break

outcome = client.get_run(run_id)
print("Outcome:", outcome["status"], outcome["output"])
```

### Cancelling an In-Flight Run

```python
from mercury_client import MercuryClient

client = MercuryClient()
run = client.start_run("Long running workload")
run_id = run["run_id"]

# Stop the run
client.stop_run(run_id)

outcome = client.get_run(run_id)
assert outcome["status"] in ("cancelled", "interrupted")
```

---

## Using `AIAgent`

`AIAgent` provides an embedded interface aligned with Hermes Agent Python library conventions:

```python
from mercury_client import AIAgent

agent = AIAgent(
    quiet_mode=True,
    save_trajectories=True,
)

response = agent.chat("Write a function to compute fibonacci numbers")
print(response)
```

> The public run API uses the target profile's configured model. Passing a non-empty `model` override to `AIAgent` or `BatchRunner` is rejected; trajectory metadata records the model actually reported by the gateway.
> Unsupported overrides rejected before work starts: `model`, `max_iterations`, `max_turns`, and `num_workers` (the gateway profile governs model and turn limits; parallel batch workers are not supported).
> Tool restrictions (`enabled_toolsets` / `disabled_toolsets`) require the target profile to be in `manual` approval mode so every tool call reaches the approval boundary; `AIAgent` revalidates approval mode and toolset catalog membership before every restricted turn and rejects policies when the gateway reports they cannot be enforced.

---

## Batch Runner

The batch runner processes a JSONL dataset of prompts, supports interruption and resume, and outputs ShareGPT-format trajectories with normalized tool statistics.

### Dataset Format (`prompts.jsonl`)

Each line is a JSON object with at least a `prompt` field:

```jsonl
{"prompt": "Write a function that finds palindromes"}
{"prompt": "Create an HTTP health check endpoint in Python"}
{"prompt": "Debug: TypeError: NoneType object is not callable"}
```

### CLI Usage

```bash
# Basic batch execution
mercury-batch --dataset_file=prompts.jsonl --batch_size=10 --run_name=eval_v1

# Resume an interrupted run
mercury-batch --dataset_file=prompts.jsonl --batch_size=10 --run_name=eval_v1 --resume

# Normalize trajectory IDs and timestamps for reproducible outputs
mercury-batch --dataset_file=prompts.jsonl --batch_size=10 --run_name=eval_v1 --normalize
```

### Output Directory Structure

All batch outputs are written to `data/<run_name>/`:

```text
data/eval_v1/
├── checkpoint.json       # Tracks completed prompt indices and content hashes
├── batch_0.jsonl         # Individual batch output
├── batch_1.jsonl
├── trajectories.jsonl    # Combined deduplicated ShareGPT trajectories
└── statistics.json       # Summary tool usage and run statistics
```

### Checkpointing and Resume Guarantees

1. **Content & Index Matching**: On `--resume`, the runner reads `checkpoint.json` and existing `batch_*.jsonl` files to determine which prompts completed.
2. **Single Retention**: Completed prompts are retained exactly once in the final `trajectories.jsonl`.
3. **Failure Retention**: Failed prompts record the failure reason under the `"error"` key and can be retried on resume.
4. **Reproducibility**: Passing `--normalize` replaces dynamic timestamps and run IDs with canonical placeholders, enabling exact comparison between evaluation runs.
5. **Atomic recovery**: `checkpoint.json` is replaced atomically. An existing but unreadable checkpoint stops resume with a recovery error instead of resetting state and minting a new batch identity.

---

## Concurrent Profile-Scoped Jobs

Mercury enforces tool restrictions and permissions per profile (e.g. through `ProfileSettings` and `agent-settings.json`). Multiple batch workloads can run concurrently against different profiles with independent tool restrictions and separate output directories:

```python
import concurrent.futures
from mercury_client import BatchRunner

def run_job(base_url, token, profile_name, dataset, output_dir):
    runner = BatchRunner(
        base_url=base_url,
        token=token,
        profile=profile_name,
        dataset_file=dataset,
        output_dir=output_dir,
        auto_approve=True,
        normalize=True,
    )
    return runner.run()

# Run two profile-scoped jobs concurrently with their own gateway credentials
with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
    job_a = executor.submit(
        run_job,
        base_url="http://127.0.0.1:8081",
        token="profile-work-token-0123456789abcdef0123456789abcdef",
        profile_name="profile-work",
        dataset="prompts.jsonl",
        output_dir="data/out_work",
    )
    job_b = executor.submit(
        run_job,
        base_url="http://127.0.0.1:8082",
        token="profile-restricted-token-0123456789abcdef0123456789abcdef",
        profile_name="profile-restricted",
        dataset="prompts.jsonl",
        output_dir="data/out_restricted",
    )
    res_a = job_a.result()
    res_b = job_b.result()

print("Job A finished:", res_a["completed_count"])
print("Job B finished:", res_b["completed_count"])
```
