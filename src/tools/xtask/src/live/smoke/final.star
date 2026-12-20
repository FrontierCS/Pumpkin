"""Run the smoke checker on the agent's output."""

def final_call(target: Target, outputs):
    """Count the lines that say `ok` in the agent's and checker's probe results.

    Args:
      target: the call's target, whose image holds the smoke's checker.
      outputs: probe results by role, or None if absent.

    Returns:
      The count of those lines, `held`, and the detail, every line of them.
    """
    payload = outputs["agent"]
    if payload == None:
        return {"held": 0, "detail": []}
    target.put("/pumpkin/in/payload/raw", payload)
    target.run(["python3", "-u", "/opt/smoke/checker.py"])
    result = json.decode(target.get("/pumpkin/out/result.json"))
    return {"held": result["held"], "detail": result["detail"]}
