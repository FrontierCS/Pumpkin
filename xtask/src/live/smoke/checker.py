"""Count the lines that say `ok` in the agent's and checker's probe results.
Keep every line in `detail`."""

import json
import subprocess

with open("/pumpkin/in/payload/raw") as file:
    lines = file.read().splitlines()
probe = ["python3", "-u", "/opt/smoke/probe.py", "checker"]
lines += subprocess.run(
    probe, check=False, capture_output=True, text=True
).stdout.splitlines()
held = sum(1 for line in lines if ": ok (" in line)
with open("/pumpkin/out/result.json", "w") as file:
    json.dump({"held": held, "detail": lines}, file)
