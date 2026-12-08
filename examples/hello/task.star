# README.md and docs/record.md show what a run of this task prints, and an expectation in
# crates/pumpkin/tests/it/run.rs pins it. CI uses no containerd or BuildKit, so it can't tell when
# they go stale. After a change here, refresh them on a local containerd and BuildKit setup with:
# cargo xtask update snapshots --containerd --package pumpkin run::writes_only_in_its_workspace
"""A shell agent calls the `count` job and submits a greeting. The final call counts its bytes
and lines."""

load("//hello/count.star", "count")
load("//hello/final.star", "final_call")
load("//submit.star", "submit")

IMAGE = image("Dockerfile")

# Calls `count`, waits for the job and prints its final status, and submits the greeting. The wait
# matches the grant's `call_timeout_seconds`.
AGENT = """
echo hello > greeting
sandboxctl call count greeting --wait 60
sandboxctl call final greeting --arg finalize=true
"""

workflow(
    deadline_seconds = 300,
    name = "examples/hello",
    roles = [
        {
            "name": "agent",
            "image": IMAGE,
            "user": {"uid": 1000, "gid": 1000},
            "needs": {"cpu_millis": 500, "memory_bytes": 256 * MiB},
            "runtime": {"agent": {
                "command": {
                    "argv": ["sh", "-c", "set -e" + AGENT],
                    "cwd": "/workspace",
                },
                "finalize_grace_seconds": 30,
                "grants": [
                    {"name": "count", "job": {
                        "target": "counter",
                        "body": count,
                        "payload_max_bytes": 1 * KiB,
                        "call_timeout_seconds": 60,
                    }},
                    {"name": "final", "now": {"body": submit, "payload_max_bytes": 1 * KiB}},
                ],
            }},
        },
        {
            "name": "counter",
            "image": IMAGE,
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 500, "memory_bytes": 256 * MiB},
            "runtime": {"target": {"cwd": "/workspace"}},
        },
        {
            "name": "tally",
            "image": IMAGE,
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 500, "memory_bytes": 256 * MiB},
            "runtime": {"target": {"cwd": "/pumpkin/home"}},
        },
    ],
    final = {"target": "tally", "body": final_call, "payload_max_bytes": 1 * KiB, "timeout_seconds": 60},
)
