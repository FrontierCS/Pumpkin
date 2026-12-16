USER = {"uid": 1000, "gid": 1000}

def _copy(runner: Runner, source, destination, member):
    runner.put(source, "/work/input", container = member)
    runner.run(["cat"], container = member)
    runner.get("/work/input", destination, container = member)

def answer(t: Target, p: Payload, step: int, key: str, flip: bool = False, *, place, shared, member):
    name = t.caller() + "-" + key
    path = "/workspace/" + name
    if not shared or step == 0:
        t.put(path, p)
    text = t.capture(["cat"], stdin = p)
    if member:
        destination = "/copies/" + name + str(step)
        t.with_runner("bridge", _copy, path, destination, member)
        path = destination + "/" + name
    return {
        "author": t.caller(),
        "target": place,
        "step": step,
        "key": key,
        "echo": text,
        "first": t.get(path),
        "flip": flip,
    }

def judge(t: Target, outputs):
    return {name: t.capture(["cat"], stdin = value) if value != None else None for name, value in outputs.items()}

def job(name, place, shared, calls, member):
    return {
        "name": name,
        "job": {
            "body": answer,
            "target": place,
            "calls": calls,
            "call_timeout_seconds": 45,
            "payload_max_bytes": 8192,
            "keywords": {"place": place, "shared": shared, "member": member},
        },
    }

def session(name, runner, commands):
    return {
        "name": name,
        "session": {
            "runner": runner,
            "instance_seconds": 30,
            "instances": 1,
            "commands": commands,
            "transfer_bytes": 8192,
        },
    }

def output(mode):
    return {"name": mode, "output": mode}

def agent(grants, grace):
    return {
        "agent": {
            "command": {"cwd": "/workspace", "argv": ["agent"]},
            "grants": grants,
            "dirs": [{"path": "/workspace", "mode": "0755"}],
            "finalize_grace_seconds": grace,
        },
    }

def target(lifetime, sessions):
    return {"target": {"cwd": "/workspace", "lifetime": lifetime, "sessions": sessions}}

def runner(names, image):
    return {
        "runner": {
            "cwd": "/work",
            "companions": [
                {"name": name, "image": image, "cwd": "/work", "user": USER}
                for name in names
            ],
        },
    }

def role(name, image, cpu, memory, runtime):
    return {
        "name": name,
        "runtime": runtime,
        "image": image,
        "needs": {"cpu_millis": cpu, "memory_bytes": memory * MiB},
        "user": USER,
    }
