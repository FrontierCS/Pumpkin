"""Run the replay and return the official timing results."""

def replay(target: Target, _outputs):
    target.run(["python3", "/opt/team/replay.py"])
    return json.decode(target.get("/pumpkin/out/result.json"))
