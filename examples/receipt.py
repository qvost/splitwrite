#!/usr/bin/env python3
"""Stamp a synthetic receipt. Pass --broken to append the stamp twice on retry."""

import os
from pathlib import Path
import sqlite3
import sys


def checkpoint(name):
    print(f"checkpoint {name}", flush=True)
    if sys.stdin.readline() != "continue\n":
        raise SystemExit("lost contact with splitwrite")


def main():
    if str(Path.cwd()) != os.environ.get("SPLITWRITE_ROOT"):
        raise SystemExit("run this fixture with splitwrite run")
    phase = sys.argv[-1]
    broken = "--broken" in sys.argv
    seed = os.environ["SPLITWRITE_SEED"]
    receipt = Path("files/receipt.txt")
    initial = f"Receipt {seed}\n"
    db = sqlite3.connect("state.sqlite")
    if phase == "init":
        receipt.parent.mkdir()
        receipt.write_text(initial)
        db.execute("PRAGMA journal_mode = WAL")
        db.execute("CREATE TABLE invoices (number TEXT PRIMARY KEY, document TEXT, paid INTEGER)")
        db.execute("INSERT INTO invoices VALUES (?, ?, 0)", (seed, receipt.name))
        db.commit()
        return
    if db.execute("SELECT paid FROM invoices").fetchone()[0]:
        return
    # Re-rendering from the input gives the same bytes after any number of retries.
    base = receipt.read_text() if broken else initial
    draft = Path("draft.txt")
    draft.write_text(base + "Paid\n")
    checkpoint("draft-written")
    draft.replace(receipt)
    checkpoint("receipt-replaced")
    db.execute("UPDATE invoices SET paid = 1")
    checkpoint("marked-paid")
    db.commit()
    checkpoint("committed")


if __name__ == "__main__":
    main()
