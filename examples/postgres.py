#!/usr/bin/env python3
"""A local, single-user PostgreSQL fixture. Each SQL batch exits before a checkpoint."""

import argparse
import csv
import json
import os
from pathlib import Path
import subprocess
import sys


SOURCE = "ready/quarterly.csv"
DEST = "published/quarterly.csv"


def checkpoint(label):
    print(f"checkpoint {label}", flush=True)
    if sys.stdin.readline() != "continue\n":
        raise SystemExit("lost contact with splitwrite")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin", type=Path, default=Path("/usr/bin"))
    parser.add_argument("--broken", action="store_true")
    parser.add_argument("phase", choices=("init", "work", "recover", "check"))
    args = parser.parse_args()
    if str(Path.cwd()) != os.environ.get("SPLITWRITE_ROOT"):
        raise SystemExit("run this fixture with splitwrite run --worker-check")
    if not args.pg_bin.is_absolute():
        raise SystemExit("--pg-bin must be absolute")
    data = Path.cwd() / "cluster"
    source = Path("files") / SOURCE
    destination = Path("files") / DEST

    def sql(statement):
        subprocess.run(
            [args.pg_bin / "postgres", "--single", "-D", data,
             "-c", "exit_on_error=on", "-c", "jit=off", "-c", "log_checkpoints=off", "postgres"],
            input=statement + "\n", text=True, stdout=subprocess.DEVNULL, check=True,
        )

    if args.phase == "init":
        subprocess.run(
            [args.pg_bin / "initdb", "-D", data, "--locale=C", "--encoding=UTF8",
             "--username=fixture", "--auth=reject", "--wal-segsize=1", "--no-sync"],
            stdout=subprocess.DEVNULL, check=True,
        )
        source.parent.mkdir(parents=True)
        destination.parent.mkdir()
        source.write_text("quarter,units\n1,128\n2,250\n")
        sql("CREATE TABLE exports (id text PRIMARY KEY, path text NOT NULL, pending text); "
            f"INSERT INTO exports VALUES ('report-94', '{SOURCE}', NULL);")
        return

    # COPY avoids parsing postgres --single's interactive display format.
    export = Path.cwd() / "mapping.csv"
    escaped = str(export).replace("'", "''")
    sql(f"COPY (SELECT id, path, pending FROM exports) TO '{escaped}' WITH (FORMAT csv);")
    with export.open(newline="") as f:
        rows = list(csv.reader(f))
    export.unlink()
    if args.phase == "check":
        records = [[row[0], row[1]] for row in rows]
        Path("splitwrite-records.json").write_text(json.dumps(records))
        return

    ((_, path, pending),) = rows
    if path == DEST:
        return
    if not args.broken and not pending:
        sql(f"UPDATE exports SET pending = '{DEST}' WHERE id = 'report-94';")
        checkpoint("publication-requested")
    if source.exists() and not destination.exists():
        source.rename(destination)
        checkpoint("published")
    elif args.broken or pending != DEST or not destination.exists() or source.exists():
        print("could not locate the export to publish", file=sys.stderr)
        raise SystemExit(75)
    sql(f"UPDATE exports SET path = '{DEST}', pending = NULL WHERE id = 'report-94';")
    checkpoint("committed")


if __name__ == "__main__":
    main()
