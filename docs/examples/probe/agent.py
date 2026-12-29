"""Run the probe here and in a runner that this agent leases, then submit what both printed."""

import json
import subprocess
import time

PROBE = ["python3", "-u", "/opt/probe/probe.py"]


def ctl(*args):
    done = subprocess.run(
        ["sandboxctl", "call", *args], stdout=subprocess.PIPE, text=True
    )
    return json.loads(done.stdout or "{}")


def settled(lease, done):
    """The lease's status once `done` holds of it, or the lease has ended."""
    while True:
        status = ctl("cpu.status", lease)
        if done(status) or status.get("state") not in {"starting", "ready", "running"}:
            return status
        time.sleep(1)


def runner():
    """The lines that the probe printed in the runner, or one that says why it printed none."""
    opened = ctl("cpu.open")
    if "lease" not in opened:
        return [f"cpu_runner probe: FAILED ({json.dumps(opened)})"]
    lease = str(opened["lease"])
    settled(lease, lambda status: status.get("state") == "ready")
    ctl("cpu.run", lease, "--", *PROBE, "cpu_runner")
    ended = settled(lease, lambda status: (status.get("last") or {}).get("end"))
    last = ended.get("last") or {}
    if last.get("end") != {"exited": {"code": 0}}:
        return [f"cpu_runner probe: FAILED ({json.dumps(ended)})"]
    return last["stdout"].splitlines()


def main():
    own = subprocess.run(
        [*PROBE, "agent"], check=True, stdout=subprocess.PIPE, text=True
    )
    lines = own.stdout.splitlines() + runner()
    with open("probes", "w") as file:
        file.write("\n".join(lines) + "\n")
    print(ctl("final", "probes", "--arg", "finalize=true"))


main()
