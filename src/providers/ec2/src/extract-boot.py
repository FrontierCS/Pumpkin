"""Extracts /ec2-boot and /sandboxd from the sandboxd image using containerd's ctr."""

import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile

USER_DATA_FILE = "/var/lib/cloud/instance/user-data.txt"
BOUNDARY = "pumpkin-ec2-part"
START_HEADER = (
    f"--{BOUNDARY}\n"
    "Content-Type: application/x-pumpkin-ec2-start\n\n"
    "pumpkin-ec2 start\n"
)
NAMESPACE = "pumpkin"
MOUNT_DIR = "/run/pumpkin-mnt"
BOOT_DEST = "/usr/local/sbin/ec2-boot"
SANDBOXD_DEST = "/opt/pumpkin/sandboxd"


def read_start() -> dict:
    with open(USER_DATA_FILE, "r", encoding="utf-8") as fh:
        text = fh.read()
    _, sep, rest = text.partition(START_HEADER)
    if not sep:
        raise RuntimeError(f"{USER_DATA_FILE} holds no pumpkin-ec2 start part")
    payload, end_sep, _ = rest.partition(f"\n--{BOUNDARY}")
    if not end_sep:
        raise RuntimeError(f"{USER_DATA_FILE} start part is missing closing boundary")
    return json.loads(payload)


def basic_auth(image_ref: str, helper: str) -> str:
    host = image_ref.split("/", 1)[0]
    key = (
        "https://index.docker.io/v1/"
        if host in ("docker.io", "registry-1.docker.io")
        else host
    )
    program = f"docker-credential-{helper}"
    proc = subprocess.run(
        [program, "get"],
        input=key.encode("utf-8"),
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).decode("utf-8", errors="replace").strip()
        raise RuntimeError(
            f"{program} get for {host} failed ({proc.returncode}): {detail}"
        )
    creds = json.loads(proc.stdout)
    if creds["Username"] == "<token>":
        raise RuntimeError(
            f"{program} get for {host} gave an identity token: expected a username and password"
        )
    login = f"{creds['Username']}:{creds['Secret']}"
    return "Basic " + base64.b64encode(login.encode("utf-8")).decode("ascii")


def pull(image_ref: str, start: dict) -> None:
    pull_cmd = [
        "/usr/bin/ctr",
        "--namespace",
        NAMESPACE,
        "images",
        "pull",
        "--platform",
        "linux/amd64",
    ]
    # Only root can read this directory, but any process can read ctr's arguments.
    with tempfile.TemporaryDirectory(dir="/run") as hosts_dir:
        if helper := start.get("credential_helper"):
            hosts = os.path.join(hosts_dir, "_default", "hosts.toml")
            os.mkdir(os.path.dirname(hosts))
            with open(hosts, "w", encoding="utf-8") as fh:
                auth = basic_auth(image_ref, helper)
                fh.write(f'[header]\nAuthorization = "{auth}"\n')
            pull_cmd.extend(["--hosts-dir", hosts_dir])
        subprocess.run([*pull_cmd, image_ref], check=True)


def main() -> int:
    start = read_start()
    image_ref = start["sandboxd_image"]
    pull(image_ref, start)

    os.makedirs(MOUNT_DIR, mode=0o700, exist_ok=True)
    os.makedirs(os.path.dirname(BOOT_DEST), mode=0o755, exist_ok=True)
    os.makedirs(os.path.dirname(SANDBOXD_DEST), mode=0o755, exist_ok=True)

    try:
        subprocess.run(
            [
                "/usr/bin/ctr",
                "--namespace",
                NAMESPACE,
                "images",
                "mount",
                "--platform",
                "linux/amd64",
                image_ref,
                MOUNT_DIR,
            ],
            check=True,
        )
        for src_name, dest in (("ec2-boot", BOOT_DEST), ("sandboxd", SANDBOXD_DEST)):
            src = os.path.join(MOUNT_DIR, src_name)
            shutil.copyfile(src, dest)
            os.chmod(dest, 0o755)
    finally:
        subprocess.run(
            [
                "/usr/bin/ctr",
                "--namespace",
                NAMESPACE,
                "images",
                "unmount",
                "--rm",
                MOUNT_DIR,
            ],
            check=False,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
