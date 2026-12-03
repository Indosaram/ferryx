# Remote desktop design notes

Design and protocol notes carried over from MahoRD when its engine moved into
`crates/ferryx-rd/`. They describe the engine as it was built there, so they still use
the MahoRD names: `maho-host` is now the `ferryx rd-host` subcommand, `maho-client` is
`ferryx-rd-client`, and every `maho-*` crate is the matching `ferryx-rd-*` crate.

There is no `ferryx-rd-host` executable. The host runs inside the `ferryx` image —
in-process in the daemon for ordinary streaming, and as `ferryx rd-host` for the
Windows LocalSystem service. A separate host binary would be a second code-signing
identity, and macOS would then require a second Screen Recording grant for it.

Inside Ferryx the daemon owns the host (`src-tauri/src/remote/remote_desktop.rs`),
pairing uses Ferryx machine grants instead of the MahoRD PIN, and the stream rides the
Ferryx end-to-end relay tunnel instead of `maho-relay`.
