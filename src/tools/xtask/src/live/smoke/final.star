"""Run the smoke checker on the agent's output."""

def final_call(target: Target, outputs):
    """Fails unless every probe says that its sandbox is confined as it should be.

    Args:
      target: the call's target, whose image holds the smoke's checker.
      outputs: probe results by role, or None if absent.

    Returns:
      What every probe said.
    """
    payload = outputs["agent"]
    if payload == None:
        fail("the agent submitted nothing")
    target.put("/pumpkin/in/payload/raw", payload)
    target.run(["python3", "-u", "/opt/smoke/checker.py"])
    result = json.decode(target.get("/pumpkin/out/result.json"))
    if result["failed"] != []:
        fail("; ".join(result["failed"]))
    return {"probes": result["probes"]}
