# splitwrite

A photo importer renames a file and then updates SQLite. Kill the process between those operations and SQLite still passes its integrity check. Record 42 points to a file that no longer exists.

Splitwrite runs a control, kills a fresh worker at each checkpoint, restarts recovery and compares the resulting record IDs, paths and file contents with the control. Each case starts with synthetic data in its own temporary directory.

## Try it

On Linux 5.3 or newer with pidfds enabled, install stable Rust and a C compiler. The binary includes SQLite.

```sh
cargo install --locked --path .
splitwrite demo                      # Expected exit code 1
splitwrite replay 1 --json           # Inspect the broken move
splitwrite demo --fixed              # All four checkpoints pass
splitwrite demo --fixed --journal delete
```

The broken importer fails after the rename and again after the uncommitted SQL update. Both retries look for the old file. The [fixed importer](src/demo.rs) commits a destination before moving the photo. Recovery checks that intent and resumes the move or completes the pending row update.

Each checkpoint waits for the runner to respond. The runner sends SIGKILL to its own worker group at the chosen point, waits for the process to exit and checks SQLite integrity and foreign keys. It checks every mapped file and compares SHA-256 digests by record ID. It also reports unreferenced files.

The worker timeout defaults to five seconds. Use `--attempts` to set the maximum number of recovery starts. Exit code 75 from recovery requests another attempt. Splitwrite exits 0 on success, 1 on a consistency or recovery failure and 2 on a setup or execution error.

This tests process crashes at explicit checkpoints. It cannot simulate a power loss or a disk that loses acknowledged writes.

Run the integration tests with `cargo test --locked`. Released under the [MIT license](LICENSE).
