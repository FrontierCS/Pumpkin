"""A bounded Ralph loop on Pumpkin's own repository. Each round, Claude Code works on the last
verified commit in a fresh trusted sandbox, and the final call accepts only a clean descendant
commit or a genuine no-change."""

load("//ralph/loop.star", "MAX_ROUNDS", "final_call")

_ROUNDS = arg("rounds", int, default = 3)
ROUNDS = _ROUNDS if _ROUNDS >= 1 and _ROUNDS <= MAX_ROUNDS else fail("rounds must be 1 to {}".format(MAX_ROUNDS))
ROUND_SECONDS = arg("round_seconds", int, default = 3 * 60 * 60)
CPUS = arg("cpus", int, default = 8)
_MODEL = arg("model", str, default = "claude-fable-5-2")
_EFFORT = arg("effort", str, default = "xhigh")
_EFFORTS = ["low", "medium", "high", "xhigh", "max"]
MODEL = _MODEL if _MODEL and not _MODEL.startswith("-") else fail("give a Claude model name")
EFFORT = _EFFORT if _EFFORT in _EFFORTS else fail("choose an effort from " + ", ".join(_EFFORTS))

# The owner of the secret file, so that Claude Code's user can read it.
UID = arg("uid", int, default = 1000)

IMAGE = image("Dockerfile", args = {"RALPH_UID": str(UID)})

workflow(
    name = "examples/ralph",
    # The agent has no work: the final call runs the rounds.
    deadline_seconds = 60,
    roles = [
        {
            "name": "start",
            "image": IMAGE,
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 100, "memory_bytes": 64 * MiB},
            "runtime": {"agent": {"command": {"argv": ["true"], "cwd": "/"}, "finalize_grace_seconds": 0}},
        },
        {
            "name": "verifier",
            "image": IMAGE,
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 1000, "memory_bytes": 1 * GiB},
            "runtime": {"target": {
                "cwd": "/work",
                "sessions": [{"name": "claude", "session": {
                    "runner": "claude",
                    "instances": 1,
                    # Each lease copies the project in and the result out around the round.
                    "instance_seconds": ROUND_SECONDS + 600,
                    "cumulative_seconds": ROUNDS * (ROUND_SECONDS + 600),
                    "transfer_bytes": 512 * MiB,
                }}],
            }},
        },
        {
            "name": "claude",
            "image": IMAGE,
            "user": {"uid": UID, "gid": UID},
            "needs": {"cpu_millis": CPUS * 1000, "memory_bytes": CPUS * 2 * GiB},
            "runtime": {"runner": {
                "cwd": "/work",
                "env": [
                    "TMPDIR=/work/tmp",
                    "XDG_CACHE_HOME=/work/cache",
                    "RALPH_MODEL=" + MODEL,
                    "RALPH_EFFORT=" + EFFORT,
                ],
            }},
            "trusted": {"secrets": ["claude_code_oauth_token"]},
        },
    ],
    final = {
        "target": "verifier",
        "body": final_call,
        "keywords": {"rounds": ROUNDS, "round_seconds": ROUND_SECONDS},
        "payload_max_bytes": 1,
        "timeout_seconds": ROUNDS * (ROUND_SECONDS + 600) + 600,
    },
)
