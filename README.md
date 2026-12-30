# splitwrite

A photo importer renames a file and then updates SQLite. Kill the process between those operations and SQLite still passes its integrity check. Record 42 points to a file that no longer exists.

Splitwrite runs a control, kills a fresh worker at each checkpoint, restarts recovery and compares the resulting record IDs, paths and file contents with the control. Each case starts with synthetic data in its own temporary directory.

## Try it

On Linux 5.3 or newer with pidfds enabled, install stable Rust and a C compiler. The binary includes SQLite.

```sh
git clone https://github.com/qvost/splitwrite.git
cd splitwrite
cargo install --locked --path .
splitwrite demo                      # Expected exit code 1
splitwrite replay 1 --json           # Inspect the broken move
splitwrite demo --fixed              # All four checkpoints pass
splitwrite demo --fixed --journal delete
```

The broken importer fails after the rename and again after the uncommitted SQL update. Both retries look for the old file. The [fixed importer](src/demo.rs) commits a destination before moving the photo. Recovery checks that intent and resumes the move or completes the pending row update.

Run `splitwrite replay 1 --attempts 1` to see the first failure with a single recovery attempt.

```text
Control passed  |  records 2  |  files 2
FAIL  #1 after renamed  |  SQLite integrity ok  |  recovery attempts 1
      attempt 1 exited 75  "record 42 still points to inbox/dawn.ppm, retry cannot find it"
      record "42" points to missing file "inbox/dawn.ppm"
      record "42" points to "inbox/dawn.ppm", expected "library/42.ppm"
      orphan file "library/42.ppm"
Cases tested 1  |  failed 1
```

Each checkpoint waits for the runner to respond. The runner sends SIGKILL to its own worker group at the chosen point, waits for the process to exit and checks SQLite integrity and foreign keys. It checks every mapped file and compares SHA-256 digests by record ID. It also reports unreferenced files.

The worker timeout defaults to five seconds. Use `--attempts` to set the maximum number of recovery starts. Exit code 75 from recovery requests another attempt. Splitwrite exits 0 on success, 1 on a consistency or recovery failure and 2 on a setup or execution error.

For CI, pass `--json` before the worker separator `--` to get one JSON object on stdout. Reports have `version: 1`, a `control` snapshot, a `cases` array and a `failed` count. Use `cases[].id` to replay a failure. Check `cases[].issues` for data differences and `cases[].attempts` for worker exit codes and stderr. Invalid options and setup errors return `version` and `error` with exit code 2.

A crash may leave the database temporarily unreadable. The JSON observation then contains an `inspection_error`. Recovery still gets a chance to rebuild the database. A state that remains unreadable after recovery fails the case. An unreadable control or unsupported file type stops the run with exit code 2.

## Interrupt recovery

```sh
splitwrite demo --fixed --crash-recovery
splitwrite replay 1.2 --fixed --json
```

The first command tests four work checkpoints and seven additional cases with a second crash. In `1.2`, the importer dies after recording the intent. Recovery moves the photo, updates the row and dies before committing. A second restart finishes the import.

`--crash-recovery` discovers the recovery checkpoints for each work interruption. Each additional case starts from its own copy of that interrupted state. `W.R` names the work checkpoint and the position in the recovery trace, counting across retries. After the second crash the attempt budget starts over. Splitwrite tests up to two injected crashes per case and stops at 256 cases or 64 MiB of compact case reports.

## Test your own importer

Use a trusted executable that generates disposable data. The [Python fixture](examples/receipt.py) marks a receipt as paid. In broken mode, retrying the replacement adds the same stamp twice. Every path still exists, so the file digest catches the bug.

```sh
query='SELECT number, document FROM invoices'
splitwrite run --query "$query" --seed 77 -- ./examples/receipt.py --broken
splitwrite replay 2 --query "$query" --seed 77 -- ./examples/receipt.py --broken
splitwrite run --query "$query" --seed 77 -- ./examples/receipt.py
```

Splitwrite resolves the executable path before changing directories. It passes your arguments unchanged, then appends one phase name.

1. `init` runs once in an empty directory. Generate a SQLite database named `state.sqlite` and a `files/` directory. Close all writers before returning. Splitwrite copies that same starting state into every case.
2. `work` performs the operation. An uninterrupted run must finish successfully, with at least one checkpoint, valid SQLite integrity and foreign keys, and every file under `files/` referenced. Subsequent runs must reach the same sequence of checkpoint names up to the selected interruption.
3. `recover` runs on a fresh copy of the crashed worker's directory. Exit 0 when done, 75 to request another start, or another nonzero code to fail the case. The final result must match the uninterrupted control. Inspection opens a separate copy of the database with its journal, so SQLite recovery during inspection leaves the worker's state alone.

For each checkpoint in `work` or `recover`, write `checkpoint NAME` and a newline to stdout, flush and wait for `continue` and a newline on stdin. Exit if the pipe closes. Send logs to stderr. For example, in Python 3,

```python
def checkpoint(name):
    print(f"checkpoint {name}", flush=True)
    if sys.stdin.readline() != "continue\n":
        raise SystemExit("lost contact with splitwrite")
```

Names can repeat. Use 1 to 80 ASCII letters, digits, underscores, periods, colons or hyphens. The runner numbers checkpoints by position starting at 1. This requires one sequential writer that waits at each boundary.

`--query` defaults to `SELECT id, path FROM records`. Supply one read-only SELECT that returns a unique integer or text ID and a relative UTF-8 path under `files/`. An integer ID and its decimal string name the same record. Use forward slashes and omit `.` and `..` components. Multiple records may share one file. Splitwrite compares only the selected columns and file bytes. Keep temporary files outside `files/` unless you want to flag them as orphans.

## Save a failing case

You can try a recovery fix against the exact files left by a crash. These commands need Python 3 and the example in this checkout.

```sh
splitwrite replay 1.2 --seed 77 --save-failure splitwrite-failures \
  --query 'SELECT number, document FROM invoices' -- ./examples/receipt.py --broken
splitwrite replay --from splitwrite-failures -- ./examples/receipt.py --broken
splitwrite replay --from splitwrite-failures -- ./examples/receipt.py
```

The first two commands fail because the receipt says `Paid` twice. The last command starts the fixed worker on the same interrupted bytes and passes.

`--save-failure DIR` writes only the first failed case, refuses to replace an existing path and creates nothing on success. The directory contains `input/` from the last injected crash, `recovered/` after the final attempt, `case.json` with the original findings and `manifest.json` with the reference state, input digests, query, seed and retry budget. The input includes SQLite sidecars. Inspect a copy if you want to open the database.

`replay --from DIR` verifies the input digests and starts only `recover` on a new private copy. It uses the saved control. For an external fixture you must supply a worker explicitly. Splitwrite saves no command to execute. Only load archives you trust. Archives and JSON can contain file names, fixture data and worker diagnostics. Review them before sharing.

## PostgreSQL and other stores

The [PostgreSQL fixture](examples/postgres.py) publishes a CSV, then records its new location. Run it as a regular user with Python 3 and PostgreSQL server binaries installed. Each invocation of Splitwrite creates its own cluster with `initdb`. The fixture uses `postgres --single` to run each SQL batch and waits for it to exit before announcing a checkpoint. There is no network listener, existing cluster or connection string.

```sh
pg_bin=$(pg_config --bindir)
splitwrite run --worker-check --timeout-ms 30000 -- ./examples/postgres.py --pg-bin "$pg_bin" --broken
splitwrite run --worker-check --timeout-ms 30000 --crash-recovery -- ./examples/postgres.py --pg-bin "$pg_bin"
```

The broken version loses track of `report-94` after publishing. The fixed version passes six cases. This exercises the application between completed SQL batches. It does not test a live server, concurrent clients or PostgreSQL crash recovery.

For another local store, use `--worker-check` and implement a fourth phase called `check`. The runner hashes `files/`, then calls the worker on the inspection copy. Write a new `splitwrite-records.json` in its working directory. Return a JSON array of string pairs like `[["report-94", "published/quarterly.csv"]]`, at most 8 MiB. Exit 0 when the check succeeds. Keep stdout empty. The runner validates IDs, relative paths and file contents as usual. The SQLite fields are `null`. The worker is responsible for checking its own database.

## Isolation and limits

**Only run fixtures you trust.** The worker runs as you, with access to your machine and network. Do not point it at real files, services or databases. Use a disposable VM or container for stronger isolation. Splitwrite never takes a PID or an existing application database as a test target.

- Workers start in private temporary directories with a cleared environment. `HOME`, `TMPDIR` and `SPLITWRITE_ROOT` point at the case directory. `PATH` is `/usr/bin:/bin`. `SPLITWRITE_SEED` is the decimal value of `--seed`, which defaults to 0. Resolve any helper script paths yourself before passing them as arguments.
- Keep the fixture to 64 MiB, 2,048 directory entries and 32 directory levels. Use ordinary UTF-8 files without links. The checker accepts up to 1,024 records. Each invocation permits 128 checkpoints and 64 KiB of stderr. These checks bound inspection, not the worker's disk use or memory.
- Keep children in the worker process group and wait for them. Splitwrite kills the group on interruption, timeout, protocol error or worker exit. It cleans up temporary directories on normal return, error, SIGINT and SIGTERM. A hard kill of the runner can leave files or processes behind. Detached processes are unsupported.

This tests process crashes at explicit checkpoints. It cannot simulate a power loss or a disk that loses acknowledged writes.

## Development

The tests require Linux, stable Rust, a C compiler and Python 3 with SQLite support. CI also runs the optional PostgreSQL test.

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
SPLITWRITE_PG_BIN="$(pg_config --bindir)" cargo test --locked --test postgres -- --ignored
```

Released under the [MIT license](LICENSE).
