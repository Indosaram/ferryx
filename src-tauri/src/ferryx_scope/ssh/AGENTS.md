# ferryx_scope/ssh (SSH remote scope)

## OVERVIEW
What the desktop stages on an SSH target for agent integration. No remote helper is installed:
the SSH remote helper (`ferryx-remote-helper`) was removed, and SSH panes run through the daemon's
direct SSH path.

- `agent_hook_core.rs`: the agent hook protocol and the `ferryx-cli agent-hook` entry point the
  staged hook scripts call.
- `agent_guard_core.rs`: the size and shape checks applied to agent hook payloads.
- `git_hook_stage.rs` / `git_shim_stage.rs`: the git hook and git shim files staged into a remote
  worktree.
- `mod.rs` `private_file`: restricts a staged file or directory to its owner (mode or ACL).

## RETIRED HELPER DRAIN (remove in the release after `remove-ssh-remote-helper`)
- `hygiene::drain`, driven by `ssh/helper_setup.rs` `drain_idle_helpers` once a host is reached
  through its daemon, retires helpers an older build left running: a helper whose `pty.list` is
  empty gets its own `retire` (Unix: a Perl client on its socket; Windows: its loopback endpoint),
  so a session that slips in after the check survives; only a helper older than `retire` (or a
  host without Perl) gets SIGTERM, after another empty `pty.list`. Its `r/<tag>/<digest>` roots
  and unused `versions/<tag>` trees are then removed, never through a symlink or reparse point.
  Any session, or a `pty.list` that errors or times out, keeps the helper and its root untouched.
- `retire` transfers nothing: an old helper with live sessions keeps them until they end.

## TESTS
- `hygiene_drain_tests.rs`: the drain of helpers that own no session (`hygiene::drain`): empty vs
  occupied vs failed `pty.list`, shared processes, and the real survey/action scripts run with
  `/bin/sh` against Perl fake helpers (Linux and macOS): `retire`, the SIGTERM fallback, a session
  racing `retire`, the `pty.list` watchdog and symlinked dirs.
