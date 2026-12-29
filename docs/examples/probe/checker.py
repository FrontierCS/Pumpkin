"""Probe this sandbox too, and sort out the failed probes of the agent's lines and this one's."""

import json
import subprocess

with open("/pumpkin/in/payload/raw") as file:
    lines = file.read().splitlines()
probe = ["python3", "-u", "/opt/probe/probe.py", "checker"]
lines += subprocess.run(
    probe, check=True, stdout=subprocess.PIPE, text=True
).stdout.splitlines()
failed = [line for line in lines if ": ok (" not in line]
with open("/pumpkin/out/result.json", "w") as file:
    json.dump({"probes": lines, "failed": failed}, file)
