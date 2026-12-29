"""Probe from inside whether a provider's sandboxes are closed: an agent's, a runner's and the
final call's target's. For whoever writes a provider. It needs no model.

The agent runs `probe.py` in its own sandbox and in a runner that it leases, and submits what both
printed. The final call runs it in its target too, and fails if any line says that a sandbox isn't
closed as it should be. With `--arg companion=true`, the runner has a companion, and so a network.
With `--arg lasts=true`, the agent does nothing until its deadline, so that you can kill the driver.
"""

load("//probe/final.star", "final_call")

IMAGE = image("Dockerfile")
USER = {"uid": 1000, "gid": 1000}
COMPANION = {"name": "peer", "image": IMAGE, "user": USER, "cwd": "/workspace"}
COMPANIONS = [COMPANION] if arg("companion", bool, default = False) else []
AGENT = ["sleep", "infinity"] if arg("lasts", bool, default = False) else ["python3", "-u", "/opt/probe/agent.py"]

workflow(
    deadline_seconds = 600,
    name = "probe",
    roles = [
        {
            "name": "agent",
            "image": IMAGE,
            "user": USER,
            "needs": {"cpu_millis": 500, "memory_bytes": 512 * MiB},
            "runtime": {"agent": {
                "command": {"argv": AGENT, "cwd": "/workspace"},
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
            "runtime": {"runner": {"cwd": "/workspace", "companions": COMPANIONS}},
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
