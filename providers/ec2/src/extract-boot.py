"""Extracts /ec2-boot and /sandboxd from the sandboxd image using containerd's ctr."""

import json
import os
import shutil
import subprocess
import sys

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


def credential_args(image_ref: str, helper: str) -> list[str]:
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
    creds = json.loads(proc.stdout.decode("utf-8"))
    username = creds.get("Username", "")
    secret = creds.get("Secret", "")
    if username == "<token>":
        return ["--refresh", secret]
    return ["--user", f"{username}:{secret}"]


def main() -> int:
    start = read_start()
    image_ref = start["sandboxd_image"]
    helper = start.get("credential_helper")

    pull_cmd = [
        "/usr/bin/ctr",
        "--namespace",
        NAMESPACE,
        "images",
        "pull",
        "--platform",
        "linux/amd64",
    ]
    if helper:
        pull_cmd.extend(credential_args(image_ref, helper))
    pull_cmd.append(image_ref)
    proc = subprocess.run(pull_cmd, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"ctr images pull {image_ref} failed (exit {proc.returncode})"
        )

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
