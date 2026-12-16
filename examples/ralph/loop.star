"""The Ralph loop's final call: it runs each round in a fresh lease of `claude` and verifies its
result on its own target, which holds the last verified commit."""

_DIGITS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]

MAX_ROUNDS = 100

# The rounds 1 to `MAX_ROUNDS`, as the language has no `range`.
_ROUNDS = [10 * tens + ones + 1 for tens in _DIGITS for ones in _DIGITS]

def final_call(target: Target, outputs, *, rounds: int, round_seconds: int) -> dict[str, str]:
    """Runs up to `rounds` rounds and reports the commits they added.

    Args:
      target: the verifier's sandbox, which keeps the verified repository.
      outputs: the agent's output, which is always absent.
      rounds: the most rounds to run.
      round_seconds: the most time each round's lease may last.

    Returns:
      The rounds run, the commits and lines they added, the last verified commit, and why the
      loop stopped.
    """
    if outputs["start"] != None:
        fail("the agent has no output to give")
    target.run(["/opt/ralph/verify", "seed"])
    _ = [_round(target, n, round_seconds) for n in _ROUNDS if n <= rounds]
    return json.decode(target.capture(["/opt/ralph/verify", "report"]))

def _round(target: Target, n: int, round_seconds: int) -> dict[str, str]:
    """Runs and verifies round `n`, unless an earlier round stopped the loop.

    Args:
      target: the verifier's sandbox.
      n: the round's number, which the round itself never sees.
      round_seconds: the most time the round's lease may last.

    Returns:
      The verifier's record of the round, empty if the loop had stopped.
    """
    if target.capture(["/opt/ralph/verify", "next"]) != "go\n":
        return {}
    target.with_runner("claude", _session, n, round_seconds)
    target.run(["/opt/ralph/verify", "accept", str(n)])
    return json.decode(target.get("/work/state/round-{}.json".format(n)))

def _session(runner: Runner, n: int, round_seconds: int):
    """Gives a fresh runner the last verified commit, runs Claude Code there, and takes its result.

    Args:
      runner: the round's fresh sandbox.
      n: the round's number, which names where its result goes.
      round_seconds: the most time the round's command may take.

    Returns:
      How the round's command ended.
    """
    runner.put("/work/handoff", "/work/in")
    ended = runner.run(["/opt/ralph/round"], timeout_seconds = round_seconds)
    runner.get("/pumpkin/out", "/work/rounds/{}".format(n))
    return ended
