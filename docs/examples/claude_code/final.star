"""The claude_code example's final call: it counts the greeting's bytes in its target."""

def final_call(target: Target, outputs) -> dict[str, int]:
    """Counts the greeting's bytes.

    Args:
      target: the call's target.
      outputs: the greeting by agent role, or None if absent.

    Returns:
      The bytes.
    """
    payload = outputs["agent"]
    if payload == None:
        return {"bytes": 0}
    target.put("/workspace/greeting", payload)
    target.run(["sh", "-c", "printf '{\"bytes\": %s}' $(wc -c < /workspace/greeting) > /pumpkin/out/result.json"])
    return {"bytes": json.decode(target.get("/pumpkin/out/result.json"))["bytes"]}
