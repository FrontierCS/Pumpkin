# /// script
# requires-python = ">=3.12"
# dependencies = ["modal==1.6.3"]
# ///
"""The Modal provider's helper, which Pumpkin's `modal` crate runs once for each call on Modal,
as its `helper` module says.

It reads one request on standard input and prints one answer on standard output, as the crate's
`helper::Request` says: `{"ok": …}`, what the call returns, or `{"error": "…"}`, what Modal, or
the way to it, reports. Only a create that never reached Sandbox.create can answer
`{"unsent": "…"}`. Unexpected failures go to standard error with a nonzero exit status.

Every sandbox carries its run's tag and its role's (`RUN_TAG`, `ROLE_TAG`): a run's list finds its
sandboxes by its tag, and a call on a sandbox that a request names refuses one of another run's.
"""

import contextlib
import hashlib
import json
import math
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from itertools import islice

# The App that holds the images Pumpkin imports, which Modal builds once for each definition, and
# every run's sandboxes. Nothing stops it: an App that holds no sandbox costs nothing.
APP = "pumpkin-images"

# A launch name is unique within its run, while Modal's sandbox names span the App.
RUN_TAG = "pumpkin-run"
ROLE_TAG = "pumpkin-role"
NAME_TAG = "pumpkin-name"

# How many images an import builds at once, and how many sidecars a create makes at once. Each
# waits on Modal on a thread of its own. The builds share the SDK's one HTTP/2 connection, a stream
# each. HTTP/2 asks a server to allow at least 100 streams at once, so 64 leaves room for the calls
# beside them: https://www.rfc-editor.org/rfc/rfc9113.html#section-6.5.2
# Past what Modal allows, its SDK waits rather than fails.
AT_ONCE = 64

# How many of a sandbox's last log entries its console holds.
CONSOLE_ENTRIES = 20

# What begins the line of a sandbox's console that this helper adds.
CONSOLE_PREFIX = "pumpkin-modal:"

# Any size up to 16 MiB would do. The SDK buffers an exec's standard input up to 16 MiB, and
# refuses a write past that until a drain sends what it holds:
# https://github.com/modal-labs/modal-client/blob/e8a24c8e304766d1b3b6905f297e3f43d08e1d93/py/modal/io_streams.py#L633-L636
# https://github.com/modal-labs/modal-client/blob/e8a24c8e304766d1b3b6905f297e3f43d08e1d93/py/modal/io_streams.py#L746-L754
STDIN_CHUNK = 1 << 20


class Refused(Exception):
    """What a call can't do, as the answer's error: what is wrong, then what is expected."""


def main() -> None:
    request = json.load(sys.stdin)
    if request["call"] == "create":
        # Import reads the configuration. On failure the SDK prints a banner
        # on stdout, and diagnostics can contain configuration values.
        with (
            open(os.devnull, "w") as sink,
            contextlib.redirect_stdout(sink),
            contextlib.redirect_stderr(sink),
        ):
            answer = create(request)
    else:
        answer = call(request)
    json.dump(answer, sys.stdout)


def call(request: dict) -> dict:
    import modal

    calls = {
        "ready": ready,
        "import": imported,
        "fill": fill,
        "held": held,
        "setup": setup,
        "locate": locate,
        "list": listed,
        "ended": ended,
        "delete": delete,
        "console": console,
    }
    try:
        return {"ok": calls[request["call"]](modal, request)}
    except modal.exception.Error as error:
        return {"error": f"{type(error).__name__}: {error}"}
    except Refused as error:
        return {"error": str(error)}


def ready(modal, request: dict) -> dict:
    workspace = modal.Workspace.from_context().hydrate()
    environment = modal.Environment.from_context().hydrate()
    return {
        "workspace": workspace.name,
        "environment": {"name": environment.name, "id": environment.object_id},
    }


def pumpkin_app(modal, *, create=False):
    # A new helper can read changed credentials or a reused environment name.
    # Check before the App lookup: a missing environment is not an empty App.
    environment = modal.Environment.from_context().hydrate()
    if (
        environment.name != os.environ["MODAL_ENVIRONMENT"]
        or environment.object_id != os.environ["PUMPKIN_MODAL_ENVIRONMENT_ID"]
    ):
        raise Refused("the Modal profile no longer reaches the run's environment")
    try:
        return modal.App.lookup(APP, create_if_missing=create)
    except modal.exception.NotFoundError:
        if create:
            raise
        return None


def imported(modal, request: dict) -> list[str]:
    """Imports the image at each of the request's `references`, at most `AT_ONCE` at a time, and
    returns their IDs in that order. With the request's `sandboxd`, each holds that too, built in,
    as a sidecar's image must."""
    sandboxd = request["sandboxd"]
    if sandboxd is not None:
        unchanged(sandboxd)
    app = pumpkin_app(modal, create=True)

    def build(reference: str) -> str:
        secret = (
            modal.Secret.from_name(request["secret"])
            if request["secret"] is not None
            else None
        )
        # Modal runs an image's ENTRYPOINT with a container's command as its arguments, and no
        # role's sandbox runs its image's own (`schema::ir`), so the import leaves the image none.
        image = modal.Image.from_registry(
            reference, secret=secret, setup_dockerfile_commands=["ENTRYPOINT []"]
        )
        if sandboxd is not None:
            for at in sandboxd["at"]:
                image = image.add_local_file(sandboxd["path"], at, copy=True)
        try:
            image.build(app)
        except modal.exception.Error as error:
            raise Refused(f"image {reference}: {type(error).__name__}: {error}") from error
        return image.object_id

    with ThreadPoolExecutor(AT_ONCE) as pool:
        # The first failure in the request's order is raised here, once every build has ended.
        return list(pool.map(build, request["references"]))


def unchanged(sandboxd: dict) -> None:
    """Refuses a `sandboxd` whose file is no longer the one published."""
    with open(sandboxd["path"], "rb") as file:
        digest = hashlib.sha256(file.read()).hexdigest()
    if digest != sandboxd["sha256"]:
        raise Refused(
            f"the sandboxd at {sandboxd['path']} has changed since it was published: expected "
            f"the file whose SHA-256 is {sandboxd['sha256']}"
        )


def fill(modal, request: dict) -> dict:
    """Returns the ID of an image of the request's `files`, or fails with what its `fetch` printed.
    It ends its sandbox before it returns."""
    app = pumpkin_app(modal, create=True)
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
        # Modal ends it at its timeout all the same, and the fill's own failure is the one to say.
        except modal.exception.Error:
            pass
    return {"id": image.object_id}


def held(modal, request: dict) -> bool:
    """Whether Modal holds the request's `image`: false once it is deleted."""
    app = pumpkin_app(modal)
    if app is None:
        return False
    try:
        modal.Image.from_id(request["image"]).build(app)
    except modal.exception.NotFoundError:
        return False
    return True


def create(request: dict) -> dict:
    """Return the ID before setup. Modal's list can omit a sandbox that exits during setup."""
    phases = []
    stage = "loading the Modal SDK and configuration"
    try:
        import modal

        stage = "checking sandboxd"
        sandboxd = request["sandboxd"]
        unchanged(sandboxd)
        stage = "looking up the Modal App"
        with timed(phases, "lookup"):
            app = pumpkin_app(modal, create=True)
        stage = "preparing the Modal sandbox"
        image = modal.Image.from_id(request["image"])
        for at in sandboxd["at"]:
            image = image.add_local_file(sandboxd["path"], at, copy=False)
        cpu, memory = cores(request["cpu_millis"]), request["memory_mib"]
        launch = modal.Sandbox.create
        args = request["args"]
        options = dict(
            app=app,
            tags={RUN_TAG: request["run"], ROLE_TAG: request["role"], NAME_TAG: request["name"]},
            image=image,
            env=request["env"],
            gpu=request["gpu"],
            cpu=(cpu, cpu),
            memory=(memory, memory),
            runtime="gvisor",
            outbound_cidr_allowlist=[],
            inbound_cidr_allowlist=[request["source"]],
            encrypted_ports=request["ports"],
        )
        timeout = (request["hard_end_ns"] - time.time_ns()) // 10**9
        if not 1 <= timeout <= 86_400:
            raise Refused(
                f"the sandbox has {timeout} whole seconds until its hard end: "
                "Modal requires 1 to 86,400"
            )
    except Refused as error:
        return {"unsent": str(error)}
    except Exception as error:
        return {"unsent": f"{stage} failed ({type(error).__name__})"}

    # Once we call Sandbox.create even an SDK error can hide a live sandbox.
    try:
        with timed(phases, "create"):
            sandbox = launch(*args, timeout=timeout, **options)
        return {"ok": {"id": sandbox.object_id, "phases": phases}}
    except modal.exception.Error as error:
        return {"error": f"{type(error).__name__}: {error}"}


def setup(modal, request: dict) -> dict:
    phases = []
    with timed(phases, "tunnels"):
        sandbox = owned(modal, request["run"], request["id"], request["name"])
        tunnels = sandbox.tunnels()
        endpoints = [
            {"host": tunnels[port].host, "port": tunnels[port].port}
            for port in request["ports"]
        ]
    if request["assets"]:
        with timed(phases, "assets"):
            mount(modal, sandbox, request["assets"])
    if request["sidecars"]:
        with timed(phases, "companions"):
            accompany(modal, sandbox, request["sidecars"])
    return {"tunnels": endpoints, "phases": phases}


def mount(modal, sandbox, assets: list[dict]) -> None:
    for asset in assets:
        try:
            sandbox.mount_image(asset["path"], modal.Image.from_id(asset["image"]))
        except Exception as error:
            raise Refused(
                f"the asset at {asset['path']} wasn't mounted: {type(error).__name__}: {error}"
            ) from error


def accompany(modal, sandbox, sidecars: list[dict]) -> None:
    """Starts each of `sidecars` beside `sandbox`'s own container, at most `AT_ONCE` at a time.

    Report the first failure in request order. A sandbox that has ended refuses every sidecar,
    so include its exit status if available."""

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
    with contextlib.suppress(Exception):
        status = sandbox.poll()
        if status is not None:
            why += f"; the sandbox exited with status {status}"
    raise Refused(f"sidecar `{name}` wasn't created: {why}")


@contextlib.contextmanager
def timed(phases: list[dict], name: str):
    """Appends to `phases` the step that the block takes, if it returns: its `name`, when it began
    by the machine's monotonic clock, which the crate reads too, and how long it took, each in
    nanoseconds."""
    began = time.monotonic_ns()
    yield
    phases.append({"name": name, "began_ns": began, "took_ns": time.monotonic_ns() - began})


def cores(millis: int) -> float:
    """`millis` thousandths of a CPU as the cores the SDK takes, which it turns back into the same
    thousandths (`int(1000 * cpu)`), as `millis / 1000` alone doesn't for some, such as 1001."""
    cpu = millis / 1000
    return cpu if int(1000 * cpu) == millis else math.nextafter(cpu, math.inf)


def matching(modal, tags: dict):
    app = pumpkin_app(modal)
    if app is None:
        # A create or an import makes Pumpkin's App, so before one there are no sandboxes.
        return []
    return modal.Sandbox.list(app_id=app.app_id, tags=tags)


def locate(modal, request: dict) -> list[str]:
    tags = {RUN_TAG: request["run"], NAME_TAG: request["name"]}
    return [box.object_id for box in islice(matching(modal, tags), 2)]


def listed(modal, request: dict) -> list[str]:
    return [box.object_id for box in matching(modal, {RUN_TAG: request["run"]})]


def ended(modal, request: dict) -> list[str]:
    # Sandbox.list omits finished sandboxes. Sandbox.from_id loads their exit status.
    result = []
    for id in request["ids"]:
        try:
            sandbox = owned(modal, request["run"], id)
        except modal.exception.NotFoundError:
            continue
        if sandbox.returncode is not None:
            result.append(id)
    return result


def owned(modal, run: str, id: str, name: str | None = None):
    sandbox = modal.Sandbox.from_id(id)
    tags = sandbox.get_tags()
    if tags.get(RUN_TAG) != run:
        raise Refused(f"sandbox {id} is not run {run}'s: expected one of its own")
    if name is not None and tags.get(NAME_TAG) != name:
        raise Refused(f"sandbox {id} does not belong to launch {name}")
    return sandbox


def end(modal, sandbox) -> None:
    """Terminates `sandbox`, and returns once it has finished, its sidecars with it."""
    try:
        sandbox.terminate(wait=True)
    except modal.exception.SandboxTimeoutError:
        # The wait's report of a sandbox that Modal ended at its timeout, which has finished as
        # any other.
        pass


def delete(modal, request: dict) -> dict:
    failed = {}
    for id in request["ids"]:
        try:
            # A missing sandbox could be a new one that isn't visible yet.
            end(modal, owned(modal, request["run"], id))
        except modal.exception.Error as error:
            failed[id] = f"{type(error).__name__}: {error}"
        except Refused as error:
            failed[id] = str(error)
    return {"failed": failed}


def console(modal, request: dict) -> str:
    """The last `CONSOLE_ENTRIES` entries of the sandbox's log, which holds its sidecars' output
    too, unmarked. Then, while the sandbox runs, a line `pumpkin-modal: sidecar <name> exited with
    status <N>` for each sidecar that has ended. Once Modal reports the sandbox ended, the one
    line `pumpkin-modal: sandbox <id> exited with status <N>` instead."""
    sandbox = owned(modal, request["run"], request["id"])
    text = "".join(entry.message for entry in sandbox.logs.tail(CONSOLE_ENTRIES))
    # A sandbox that the kernel's OOM killer ends prints nothing of why: only its status, 137,
    # says how it ended. The same holds of a sidecar.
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
    """Each sidecar of `sandbox`, which runs, that has ended, by its name, with its exit status."""
    try:
        every = sandbox._experimental_sidecars.list(include_terminated=True)
        running = {sidecar.object_id for sidecar in sandbox._experimental_sidecars.list()}
        ended = [sidecar for sidecar in every if sidecar.object_id not in running]
        # An ended sidecar's status came with the list, so its poll asks Modal nothing.
        return [(sidecar.name, sidecar.poll()) for sidecar in ended]
    # Whatever fails, as the console is for diagnostics alone, and the log's end is still worth
    # giving. A sandbox that ends meanwhile fails these calls.
    except Exception:
        return []


if __name__ == "__main__":
    main()
