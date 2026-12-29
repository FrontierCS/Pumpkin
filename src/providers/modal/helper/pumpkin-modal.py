# /// script
# requires-python = ">=3.12"
# dependencies = ["modal==1.7.0"]
# ///

import contextlib
import json
import math
import sys
import time
from concurrent.futures import ThreadPoolExecutor

APP = "pumpkin-images"

RUN_TAG = "pumpkin-run"
ROLE_TAG = "pumpkin-role"

# How many images an import builds at once, and how many sidecars a create makes at once. Each
# waits on Modal on a thread of its own. The builds share the SDK's one HTTP/2 connection, a stream
# each. HTTP/2 asks a server to allow at least 100 streams at once, so 64 leaves room for the calls
# beside them: https://www.rfc-editor.org/rfc/rfc9113.html#section-6.5.2
# Past what Modal allows, its SDK waits rather than fails.
AT_ONCE = 64

LISTED_EVERY = 0.5

CONSOLE_ENTRIES = 20

CONSOLE_PREFIX = "pumpkin-modal:"

# Any size up to 16 MiB would do. The SDK buffers an exec's standard input up to 16 MiB, and
# refuses a write past that until a drain sends what it holds:
# https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/io_streams.py#L632-L635
# https://github.com/modal-labs/modal-client/blob/e2b9471f55b160328439a347c117f87a21ac7b69/py/modal/io_streams.py#L746-L754
STDIN_CHUNK = 1 << 20


class Refused(Exception):
    pass


class ModalFailed(Exception):
    pass


def main() -> None:
    request = json.load(sys.stdin)
    import modal

    calls = {
        "ready": ready,
        "import": imported,
        "fill": fill,
        "held": held,
        "create": create,
        "list": listed,
        "delete": delete,
        "console": console,
    }
    try:
        answer = {"ok": calls[request["call"]](modal, request)}
    except modal.exception.Error as error:
        answer = {"error": f"{type(error).__name__}: {error}"}
    except ModalFailed as error:
        answer = {"error": str(error)}
    except Refused as error:
        answer = {"refused": str(error)}
    json.dump(answer, sys.stdout)


def ready(modal, request: dict) -> dict:
    workspace = modal.Workspace.from_context().hydrate()
    if not workspace.name:
        raise Refused(
            "Modal gives no name for the profile's workspace: use a profile of a named workspace, "
            "which a reap can check"
        )
    environment = modal.Environment.from_context().hydrate()
    if not environment.name or not environment.object_id:
        raise Refused(
            "Modal gives no name or ID for the profile's environment: use a profile whose "
            "environment has both, which a reap can check"
        )
    return {
        "workspace": workspace.name,
        "environment": {"name": environment.name, "id": environment.object_id},
    }


def same_environment(modal, request: dict) -> None:
    environment = modal.Environment.from_context().hydrate()
    found = {"name": environment.name, "id": environment.object_id}
    recorded = request["environment"]
    if found != recorded:
        raise Refused(
            f"the Modal profile reaches environment `{found['name']}` ({found['id']}), but the run "
            f"ran in `{recorded['name']}` ({recorded['id']}): restore that environment, or use a "
            "profile that reaches it"
        )


def pumpkin_app(modal, request: dict, *, create=False):
    same_environment(modal, request)
    try:
        return modal.App.lookup(APP, create_if_missing=create)
    except modal.exception.NotFoundError:
        if create:
            raise
        return None


def imported(modal, request: dict) -> list[str]:
    sandboxd = request["sandboxd"]
    app = pumpkin_app(modal, request, create=True)

    def build(reference: str) -> str:
        secret = (
            modal.Secret.from_name(request["secret"])
            if request["secret"] is not None
            else None
        )
        image = modal.Image.from_registry(
            reference, secret=secret, setup_dockerfile_commands=["ENTRYPOINT []"]
        )
        if sandboxd is not None:
            for at in sandboxd["at"]:
                image = image.add_local_file(sandboxd["path"], at, copy=True)
        try:
            image.build(app)
        except modal.exception.Error as error:
            raise ModalFailed(f"image {reference}: {type(error).__name__}: {error}") from error
        return image.object_id

    with ThreadPoolExecutor(AT_ONCE) as pool:
        return list(pool.map(build, request["references"]))


def fill(modal, request: dict) -> dict:
    app = pumpkin_app(modal, request, create=True)
    cpu = cores(request["cpu_millis"])
    sandbox = modal.Sandbox.create(
        *request["args"],
        app=app,
        tags={RUN_TAG: request["run"]},
        image=modal.Image.debian_slim(python_version=request["python"]),
        cpu=cpu,
        memory=request["memory_mib"],
        timeout=request["timeout_seconds"],
    )
    try:
        sandbox.mount_image(request["at"], modal.Image.from_scratch())
        fetch = sandbox.exec(*request["fetch"])
        files = json.dumps(request["files"]).encode()
        for start in range(0, len(files), STDIN_CHUNK):
            fetch.stdin.write(files[start : start + STDIN_CHUNK])
            fetch.stdin.drain()
        fetch.stdin.write_eof()
        fetch.stdin.drain()
        status = fetch.wait()
        if status != 0:
            said = fetch.stderr.read().strip()
            raise Refused(
                f"the fill's sandbox {sandbox.object_id} fetched the asset's files with status "
                f"{status}: {said}"
            )
        image = sandbox.snapshot_directory(
            request["at"], timeout=request["snapshot_seconds"], ttl=request["ttl_seconds"]
        )
    finally:
        try:
            end(modal, sandbox)
        except modal.exception.Error:
            pass
    return {"id": image.object_id}


def held(modal, request: dict) -> bool:
    app = pumpkin_app(modal, request)
    if app is None:
        return False
    try:
        modal.Image.from_id(request["image"]).build(app)
    except modal.exception.NotFoundError:
        return False
    return True


def create(modal, request: dict) -> dict:
    timeout = request["hard_end"] - int(time.time())
    if timeout <= 0:
        raise Refused("the create's hard end has passed: expected one to come")
    sandboxd = request["sandboxd"]
    run = request["run"]
    phases = []
    with timed(phases, "lookup"):
        app = pumpkin_app(modal, request, create=True)
    image = modal.Image.from_id(request["image"])
    for at in sandboxd["at"]:
        image = image.add_local_file(sandboxd["path"], at, copy=False)
    cpu, memory = cores(request["cpu_millis"]), request["memory_mib"]
    with timed(phases, "create"):
        sandbox = modal.Sandbox.create(
            *request["args"],
            app=app,
            tags={RUN_TAG: run, ROLE_TAG: request["role"]},
            image=image,
            env=request["env"],
            timeout=timeout,
            gpu=request["gpu"],
            cpu=(cpu, cpu),
            memory=(memory, memory),
            runtime="gvisor",
            outbound_policy=modal.OutboundPolicy(routes=[modal.OutboundRoute.any().block()]),
            inbound_cidr_allowlist=[request["source"]],
            encrypted_ports=request["ports"],
        )
    with timed(phases, "tunnels"):
        tunnels = sandbox.tunnels()
    with timed(phases, "list"):
        while sandbox.object_id not in ids(modal, app, run) and sandbox.poll() is None:
            time.sleep(LISTED_EVERY)
    if request["assets"]:
        with timed(phases, "assets"):
            mount(modal, sandbox, request["assets"])
    if request["sidecars"]:
        with timed(phases, "companions"):
            accompany(modal, sandbox, request["sidecars"])
    return {
        "id": sandbox.object_id,
        "tunnels": [
            {"host": tunnels[port].host, "port": tunnels[port].port} for port in request["ports"]
        ],
        "phases": phases,
    }


def mount(modal, sandbox, assets: list[dict]) -> None:
    for asset in assets:
        try:
            sandbox.mount_image(asset["path"], modal.Image.from_id(asset["image"]))
        except Exception as error:
            why = f"{type(error).__name__}: {error}"
            break
    else:
        return
    was = "is ended"
    try:
        end(modal, sandbox)
    except modal.exception.Error as error:
        was = f"wasn't ended ({type(error).__name__}: {error}), so the run's list finds it"
    raise ModalFailed(
        f"the asset at {asset['path']} wasn't mounted in sandbox {sandbox.object_id}: {why}; the "
        f"sandbox {was}"
    )


def accompany(modal, sandbox, sidecars: list[dict]) -> None:

    def start(sidecar: dict) -> str | None:
        try:
            sandbox._experimental_sidecars.create(
                *sidecar["args"],
                name=sidecar["name"],
                image=modal.Image.from_id(sidecar["image"]),
                env=sidecar["env"],
                outbound_cidr_allowlist=[],
            )
        except Exception as error:
            return f"{type(error).__name__}: {error}"
        return None

    with ThreadPoolExecutor(AT_ONCE) as pool:
        failures = list(pool.map(start, sidecars))
    failed = [(sidecar["name"], why) for sidecar, why in zip(sidecars, failures) if why]
    if not failed:
        return
    name, why = failed[0]
    was = "is ended"
    try:
        status = sandbox.poll()
        if status is not None:
            was = f"had exited with status {status}"
    except modal.exception.Error:
        pass
    try:
        end(modal, sandbox)
    except modal.exception.Error as error:
        was = f"wasn't ended ({type(error).__name__}: {error}), so the run's list finds it"
    raise ModalFailed(
        f"sidecar `{name}` of sandbox {sandbox.object_id} wasn't created: {why}; the sandbox {was}"
    )


@contextlib.contextmanager
def timed(phases: list[dict], name: str):
    began = time.monotonic_ns()
    yield
    phases.append({"name": name, "began_ns": began, "took_ns": time.monotonic_ns() - began})


def cores(millis: int) -> float:
    cpu = millis / 1000
    return cpu if int(1000 * cpu) == millis else math.nextafter(cpu, math.inf)


def ids(modal, app, run: str) -> list[str]:
    return [box.object_id for box in modal.Sandbox.list(app_id=app.app_id, tags={RUN_TAG: run})]


def listed(modal, request: dict) -> list[dict]:
    run = request["run"]
    app = pumpkin_app(modal, request)
    if app is None:
        return []
    sandboxes = modal.Sandbox.list(app_id=app.app_id, tags={RUN_TAG: run})
    return [{"id": box.object_id, "ended": box.returncode is not None} for box in sandboxes]


def owned(modal, run: str, id: str):
    try:
        sandbox = modal.Sandbox.from_id(id)
        tags = sandbox.get_tags()
    except modal.exception.NotFoundError:
        return None
    if tags.get(RUN_TAG) != run:
        raise Refused(f"sandbox {id} is not run {run}'s: expected one of its own")
    return sandbox


def end(modal, sandbox) -> None:
    try:
        sandbox.terminate(wait=True)
    except modal.exception.SandboxTimeoutError:
        pass


def delete(modal, request: dict) -> dict:
    same_environment(modal, request)
    failed = {}
    for id in request["ids"]:
        try:
            sandbox = owned(modal, request["run"], id)
            if sandbox is not None:
                end(modal, sandbox)
        except modal.exception.Error as error:
            failed[id] = {"error": f"{type(error).__name__}: {error}"}
        except Refused as error:
            failed[id] = {"refused": str(error)}
    return {"failed": failed}


def console(modal, request: dict) -> str:
    same_environment(modal, request)
    sandbox = owned(modal, request["run"], request["id"])
    if sandbox is None:
        raise Refused(f"Modal holds no sandbox {request['id']}: expected one of the run's")
    text = "".join(entry.message for entry in sandbox.logs.tail(CONSOLE_ENTRIES))
    status = sandbox.poll()
    if status is None:
        lines = [f"sidecar {name} exited with status {code}" for name, code in exited(sandbox)]
    else:
        lines = [f"sandbox {sandbox.object_id} exited with status {status}"]
    if not lines:
        return text
    if text and not text.endswith("\n"):
        text += "\n"
    return text + "".join(f"{CONSOLE_PREFIX} {line}\n" for line in lines)


def exited(sandbox) -> list[tuple[str, int]]:
    try:
        every = sandbox._experimental_sidecars.list(include_terminated=True)
        running = {sidecar.object_id for sidecar in sandbox._experimental_sidecars.list()}
        ended = [sidecar for sidecar in every if sidecar.object_id not in running]
        return [(sidecar.name, sidecar.poll()) for sidecar in ended]
    except Exception:
        return []


if __name__ == "__main__":
    main()
