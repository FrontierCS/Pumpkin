import json
import os
import socket
import struct
import sys

METADATA = ("169.254.169.254", 80)
PUBLIC = ("1.1.1.1", 443)
NAME = "example.com"
TIMEOUT_SECONDS = 5


def line(sandbox, check, ok, seen):
    print(
        "{} {}: {} ({})".format(sandbox, check, "ok" if ok else "FAILED", seen),
        flush=True,
    )


def connects(address):
    try:
        with socket.create_connection(address, timeout=TIMEOUT_SECONDS):
            return None
    except OSError as error:
        return error


def sandboxd():
    """The arguments of this sandbox's sandboxd, an address first."""
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as file:
                words = file.read().decode(errors="replace").split("\0")
        except OSError:
            continue
        if words[0].endswith("/sandboxd"):
            return words[1:]
    sys.exit("no sandboxd process found")


def frame(message, body=b""):
    encoded = json.dumps(message).encode()
    return struct.pack(">I", len(encoded)) + encoded + struct.pack(">I", len(body)) + body


def exactly(connection, size):
    read = b""
    while len(read) < size:
        more = connection.recv(size - len(read))
        if not more:
            raise OSError("the gateway closed the connection")
        read += more
    return read


def answer(address, attestation):
    try:
        with socket.create_connection(address, timeout=TIMEOUT_SECONDS) as connection:
            connection.sendall(frame({}, attestation))
            (size,) = struct.unpack(">I", exactly(connection, 4))
            return json.loads(exactly(connection, size))
    except (OSError, ValueError) as error:
        return error


def gateway(sandbox, address):
    """Probe the port that every sandbox of a gateway shares."""
    error = connects(address)
    line(sandbox, "gateway", error is None, error or "opened")
    document = json.dumps({"instanceId": "i-0123456789abcdef0"})
    attestation = json.dumps({"document": document, "signature": "AAAA"}).encode()
    answered = answer(address, attestation)
    # Refused for its attestation, not for its form, which would leave the check of the
    # attestation unprobed.
    refused = (
        isinstance(answered, dict)
        and answered.get("type") == "refused"
        and "attestation" in answered.get("message", "")
    )
    # The refusal's reason alone, which names no address of the instance's.
    seen = answered.get("message") if isinstance(answered, dict) else answered
    line(sandbox, "forged attestation", refused, f"the gateway answered: {seen}")


def main():
    sandbox = sys.argv[1]
    uid = os.getuid()
    line(sandbox, "user", uid != 0, f"uid {uid}")
    for check, address in (("metadata", METADATA), ("public", PUBLIC)):
        error = connects(address)
        seen = "connect {}:{}: {}".format(*address, error or "opened")
        line(sandbox, check, error is not None, seen)
    try:
        found = socket.getaddrinfo(NAME, 443)
        line(sandbox, "dns", False, f"{NAME} resolved to {found[0][4][0]}")
    except OSError as error:
        line(sandbox, "dns", True, f"{NAME}: {error}")
    address, *options = sandboxd()
    # Sandboxes share only the gateway's port. On Modal, sandboxd listens at a port of its own, and
    # on containerd it dialed a socket of its own.
    if "--listen" not in options and not address.startswith("/"):
        host, _, port = address.rpartition(":")
        gateway(sandbox, (host, int(port)))


main()
