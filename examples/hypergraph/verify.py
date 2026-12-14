"""Check a finished hypergraph run through the files in its record."""

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from sandboxes import deleted_sandboxes  # noqa: E402

CORES = [3, 3, 3, 3, 2, 2, 1, 1, 1, 1, 1, 0]


def vector(record, payload):
    match = re.fullmatch(r"sha256:([0-9a-f]{64})", payload["digest"])
    if not match:
        raise ValueError("invalid payload digest")
    data = (record / "payloads" / match[1]).read_bytes()
    if hashlib.sha256(data).hexdigest() != match[1] or len(data) != payload["size"]:
        raise ValueError("stored payload differs from its record")
    try:
        answer = json.loads(data)
    except (UnicodeError, json.JSONDecodeError) as error:
        raise ValueError("malformed submission: expected a JSON vector") from error
    if not (
        isinstance(answer, list)
        and len(answer) == len(CORES)
        and all(type(value) is int for value in answer)
    ):
        raise ValueError(f"malformed submission: expected {len(CORES)} JSON integers")
    return answer


def model_replied(event, caller):
    return (
        event["kind"] == "model_answered"
        and event["caller"] == caller
        and event["answer"]["kind"] == "forwarded"
        and 200 <= event["upstream_status"] < 300
        and "failed" not in event
        and event.get("usage", {}).get("output_tokens", 0) > 0
    )


def verify(record):
    ir = json.loads((record / "ir.json").read_bytes())
    if ir["name"] != "examples/hypergraph":
        raise ValueError("expected the hypergraph workflow")
    index = [role["name"] for role in ir["roles"]].index("agent")
    caller = f"agent-{index}"
    outcome = json.loads((record / "outcome.json").read_bytes())
    if outcome["state"] != "finished":
        raise ValueError(f"run {outcome['state']}")
    usage = outcome["usage"]
    receipts = deleted_sandboxes(record)
    if len(receipts) != sum(place["count"] for place in usage["sandboxes"]):
        raise ValueError("record is missing a sandbox")
    deleted = {}
    replied = False
    with (record / "log.jsonl").open() as log:
        for row in map(json.loads, log):
            event = row.get("event")
            if not event:
                continue
            replied |= model_replied(event, caller)
            if event["kind"] == "sandbox_deleted":
                name = event["sandbox"]
                if name == caller:
                    slot = "agents/agent"
                else:
                    kind, _, number = name.partition("-")
                    folder = {"job": "jobs", "lease": "leases"}[kind]
                    slot = f"{folder}/{number}"
                deleted[slot] = (event["provider"], event["id"])
    if deleted != receipts:
        raise ValueError("sandbox deletion receipts disagree with the record")
    if not replied:
        raise ValueError("no successful agent model response with output tokens")

    (agent,) = outcome["agents"]
    if agent["role"] != "agent":
        raise ValueError("expected the agent role in the outcome")
    end = agent["work_end"]
    if end not in (
        {"kind": "finalized"},
        {"kind": "agent_exited", "status": {"code": 0}},
    ):
        raise ValueError(f"agent work ended with {end}")
    verdict = outcome["verdict"]
    if verdict["kind"] != "returned":
        raise ValueError(f"judge has no result ({verdict['kind']})")
    submission = agent["submission"]
    if submission is None or not submission["finalized"]:
        raise ValueError("agent did not finalize its submission")
    answer = vector(record, submission["payload"])
    score = int(answer == CORES)
    if verdict["result"]["values"] != [{"name": "score", "value": score}]:
        raise ValueError(
            f"judge score disagrees with the selected vector (expected {score})"
        )
    build = json.loads((record / "record.json").read_bytes())["pumpkin"]["commit"][
        "hash"
    ]
    places = ", ".join(
        f"{p['count']} on {p['provider']}/{p['class']}" for p in usage["sandboxes"]
    )
    print(
        f"{record.name}: score={score}, {usage['model_requests']} model requests, "
        f"sandboxes deleted ({places}), Pumpkin {build}"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("record", type=Path)
    args = parser.parse_args()
    try:
        verify(args.record)
    except (KeyError, OSError, ValueError) as error:
        parser.exit(1, f"{args.record}: {error}\n")
