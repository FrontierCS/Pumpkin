"""Probe sandbox confinement in an agent, a runner lease and the final call's target, without
a model.

The agent runs `probe.py` in its own sandbox and in a runner that it leases, and submits what both
printed. The final call runs it in its target too, and fails if any line says that a sandbox isn't
confined as it should be.
"""

load("//smoke/final.star", "final_call")

IMAGE = image("Dockerfile")
USER = {"uid": 1000, "gid": 1000}

workflow(
    deadline_seconds = 600,
    name = "smoke",
    roles = [
        {
            "name": "agent",
            "image": IMAGE,
            "user": USER,
            "needs": {"cpu_millis": 500, "memory_bytes": 512 * MiB},
            "runtime": {"agent": {
                "command": {"argv": ["python3", "-u", "/opt/smoke/agent.py"], "cwd": "/workspace"},
                "finalize_grace_seconds": 0,
                "grants": [
                    {"name": "cpu", "session": {"runner": "cpu_runner", "instances": 1, "instance_seconds": 300, "commands": 1, "transfer_bytes": 1 * KiB}},
                    {"name": "final", "output": "submit"},
                ],
            }},
        },
        {
            "name": "cpu_runner",
            "image": IMAGE,
            "user": USER,
            "needs": {"cpu_millis": 1000, "memory_bytes": 1 * GiB},
            "runtime": {"runner": {"cwd": "/workspace"}},
        },
        {
            "name": "checker",
            "image": image("checker/Dockerfile"),
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 500, "memory_bytes": 512 * MiB},
            "runtime": {"target": {"cwd": "/pumpkin/home"}},
        },
    ],
    final = {"target": "checker", "body": final_call, "payload_max_bytes": 64 * KiB, "timeout_seconds": 300},
)
