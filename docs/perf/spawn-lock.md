# Daemon spawn admission

`DaemonSessionService::handle_spawn` used to hold the global `spawn_lock` from the idempotency
lookup to the end of the PTY fork, so every pane of every workspace was created one after the
other. Restoring a window full of panes paid the sum of all forks.

## What the global lock protected

1. **Idempotency by `client_request_id`.** A retried or duplicated request returns the session the
   first one created; it never creates a second one.
2. **Reserved identities.** A requested session id, and the agent conversation a resume/continue
   adopts (`provider_session_claims`, `admit_continue`, the omo owner walk), belong to one pane.
3. **Admission counts.** The machine session capacity check counts live journal sessions.
4. **Journal order.** Machine `createSession` runs `reconcile -> begin -> spawn -> commit_spawn`
   under the lock, and `close_machine` / `handle_unregister_workspace` take it to exclude spawns.

## What holds them now

- **Spawn claims (`SpawnClaims`).** Under `spawn_lock` (or, for a local split, the claim table's
  own mutex alone) a spawn replays the idempotency cache and the `client_request_id` index of
  `session_metadata`, and otherwise inserts a claim naming its request id, its requested session
  id and its agent conversation. A spawn whose keys collide with a claim in flight waits for that
  claim to be released and then replays again, so 50 duplicates of one request still yield one
  session. The claim moves into the blocking spawn worker and is dropped only after the session's
  cache entry and metadata are published, or after the spawn failed. A failed spawn therefore
  releases its claim and a retry starts clean.
- **Per-workspace admission.** A local spawn then takes the workspace's `split_admission` gate
  (the same one a local split holds) and, inside the worker, the workspace's worktree gate. The
  catalog `mutation_gate` is held only while the spawn resolves its target, not across the fork.
  Spawns into different workspaces fork in parallel; spawns into one workspace stay ordered.
- **Global lock, unchanged.** Machine spawns and SSH spawns keep `spawn_lock` for their whole
  life, so machine capacity, `reconcile -> begin -> commit_spawn` and the `journal -> inner` lock
  order are exactly what they were. `close_machine` and `handle_unregister_workspace` still take
  it; unregister also waits for in-flight local spawns through the worktree gate, which every
  workspace mutation takes first.

Lock order: `split_admission` -> worktree gate -> `mutation_gate`; `spawn_lock` -> claim table.
A local spawn never holds `spawn_lock` while it waits for a workspace gate.

## Ownership pruning

Dead ownership (metadata, cache entries, provider claims) was swept on every spawn. Now each
spawn validates only the entries it reads (the cache hit, the sessions indexed under its request
id, its provider claim and its requested id) and releases the dead ones. The full sweep runs on the
next spawn after a session exit.

## Login PATH

`ipc::agents::search_paths()` runs the user's login shell once per process (bounded at 2 s). The
headless daemon resolves it on a blocking worker at boot, and a spawn awaits that value for at
most 2 s before entering its worker, so no tokio worker ever waits on the login shell.
