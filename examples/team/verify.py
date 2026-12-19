"""Print each role's status and score, and the team's, from a team run's outcome.json."""

import json
import sys

outcome = sys.stdin.read()
verdict = json.loads(outcome).get("verdict", {}) if outcome else {}
if verdict.get("kind") != "returned":
    sys.exit("the run ended without a result")
result = {value["name"]: value["value"] for value in verdict["result"]["values"]}
for row in result["roles"]:
    print(f"{row['role']}: {row['status']}, score {row['score']}")
print(f"best {result['score']}")
