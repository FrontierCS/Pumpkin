"""Check a finished run's sandbox journal and return physical IDs by slot."""

import hashlib
import json

PAGE = 4096
PREFIX = 68  # ["<64 hex digits>",
EMPTY = b" " * (PAGE - 1) + b"\n"
END = b"\t" + EMPTY[1:]


def deleted_sandboxes(record):
    slots = {}
    with (record / "sandboxes.jsonl").open("rb") as journal:
        while True:
            offset = journal.tell()
            line = journal.readline(1024 * 1024)
            if line == END:
                break
            # The digest covers the padded update through the closing bracket and LF.
            digest = hashlib.sha256(
                record.name.encode() + offset.to_bytes(8, "little") + line[PREFIX:]
            ).hexdigest()
            if (
                len(line) % PAGE
                or not line.startswith(f'["{digest}",'.encode())
                or not line.endswith(b"]\n")
            ):
                raise ValueError(f"invalid sandbox journal at byte {offset}")
            update = json.loads(line[PREFIX:-2])
            slot = update["slot"]
            if update["receipt"] is None:
                slots.pop(slot, None)
            else:
                slots[slot] = update["receipt"]
        while page := journal.read(PAGE):
            if page != EMPTY:
                raise ValueError("invalid sandbox journal after end marker")
        if journal.tell() < 32 * PAGE:
            raise ValueError("truncated sandbox journal")

    deleted = {}
    for slot, receipt in slots.items():
        if (
            receipt["state"] != "created"
            or receipt.get("delete") != {"state": "deleted"}
        ):
            raise ValueError(f"{slot} was not deleted")
        deleted[slot] = (receipt["provider"], receipt["id"])
    return deleted
