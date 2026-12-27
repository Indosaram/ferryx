# Real launchd supervisor gate (Darwin only)

Run on a Mac with a logged-in GUI session, from a clean checkout:

```bash
scripts/build-remote.sh p2-keeper --os darwin -- \
  'cd crates/ferryx-ptykeeper && cargo build --bin ferryx-ptykeeper && cd ../../src-tauri && \
   FERRYX_REAL_LAUNCHD_SUPERVISOR=1 cargo test --test integration daemon_crash_supervisor_real_keeper_acceptance:: -- --include-ignored --test-threads=1'
```

The harness bootstraps its own private launchd labels and never touches the production daemon.
Prerequisites and isolation rules are in the header of
`src-tauri/tests/daemon_crash_supervisor_real_keeper_acceptance.rs`.
