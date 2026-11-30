"""The hello example's final call: it counts the greeting's bytes and lines in its target."""

def final_call(target: Target, submissions) -> dict[str, int]:
    """Counts the greeting's bytes and lines.

    Args:
      target: the call's target.
      submissions: the greeting by agent role, or None if absent.

    Returns:
      The bytes and the lines, in the order the run shows them.
    """
    payload = submissions["agent"]
    if payload == None:
        return {"bytes": 0, "lines": 0}
    target.put("/workspace/greeting", payload)
    target.run(["sh", "-c", "printf '{\"bytes\": %s, \"lines\": %s}' $(wc -c < /workspace/greeting) $(wc -l < /workspace/greeting) > /pumpkin/out/result.json"])
    result = json.decode(target.get("/pumpkin/out/result.json"))
    return {"bytes": result["bytes"], "lines": result["lines"]}
