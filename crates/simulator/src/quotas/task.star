load("//calls.star", "agent", "judge", "output", "role", "runner", "session", "target")

def _sleep(r: Runner):
    r.run(["sleep", "3600"])

def _send(r: Runner):
    r.put("/workspace/source", "/work/input")

def check(t: Target, p: Payload, block: bool = False, copy: bool = False):
    if block:
        t.with_runner("bridge", _sleep)
    if copy:
        t.put("/workspace/source", p)
        t.with_runner("bridge", _send)
    return {"caller": t.caller(), "echo": t.capture(["cat"], stdin = p)}

def task(lifetime, calls, total, timeout, life, instances, budget, transfer):
    src = image("root/Dockerfile")
    dst = image("judge/Dockerfile")
    job = {"name": "check", "job": {
        "target": "site",
        "body": check,
        "calls": calls,
        "cumulative_seconds": total,
        "call_timeout_seconds": timeout,
        "payload_max_bytes": 8192,
    }}
    box = {"name": "box", "session": {
        "runner": "worker",
        "instances": instances,
        "instance_seconds": life,
        "cumulative_seconds": budget,
        "commands": 1,
        "transfer_bytes": 8192,
    }}
    bridge = {"name": "bridge", "session": {
        "runner": "relay",
        "instances": 1,
        "instance_seconds": life,
        "transfer_bytes": transfer,
    }}
    owner = agent([job, box, session("other", "spare", 1), output("finish")], 5)["agent"]
    files = [{"path": "/workspace/source", "mode": "0600", "content": "message"}]
    workflow(
        name = "quotas",
        deadline_seconds = 60,
        roles = [
            role("owner", src, 500, 256, {"agent": owner | {"files": files}}),
            role("peer", src, 500, 256, agent([job, box], 5)),
            role("site", dst, 500, 256, target(lifetime, [bridge])),
            role("worker", src, 500, 256, runner([], src)),
            role("spare", src, 500, 256, runner([], src)),
            role("relay", src, 500, 256, runner([], src)),
            role("judge", dst, 500, 256, target("per_call", [])),
        ],
        final = {"target": "judge", "body": judge, "payload_max_bytes": 8192, "timeout_seconds": 30},
    )
