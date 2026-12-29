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


def addresses(name):
    try:
        return {found[4][0] for found in socket.getaddrinfo(name, 22)}
    except OSError:
        return set()


def machines():
    """Where the sandbox's machine or a gateway may be: the first address of each network that it is
    on, the one address that a route leads to, and each gateway."""
    with open("/proc/net/route") as file:
        routes = [line.split() for line in file.readlines()[1:]]
    found = set()
    for route in routes:
        network, gateway, mask = (
            struct.unpack("<I", bytes.fromhex(route[n]))[0] for n in (1, 2, 7)
        )
        found.add(network if mask == 0xFFFFFFFF else network + 1)
        found.add(gateway)
    for address in sorted(found - {0, 1}):
        yield socket.inet_ntoa(struct.pack(">I", address))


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
    # One that refuses a connection is there.
    own = addresses(socket.gethostname()) | addresses("peer")
    for machine in machines():
        error = connects((machine, 22))
        there = error is None or isinstance(error, ConnectionRefusedError)
        seen = f"connect {machine}:22: {error or 'opened'}"
        if machine in own:
            there, seen = False, f"{machine} is the sandbox's own"
        line(sandbox, "machine", not there, seen)


main()
