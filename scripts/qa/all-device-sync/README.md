# All-device continuity check

Starts two machines, each with its own Ferryx daemon and desktop app, and two phone pages on one
Linux host, does with them what a person would, and compares every client with the owner's documents
after every step. Everything talks over 127.0.0.1 through an account server and relay of the run.

```bash
bun scripts/qa/all-device-sync/run.mjs --evidence "$HOME/.cache/all-device-sync"
```

Exit code 0: every comparison held and nothing was left behind. 1: something failed; `report.json`
in the evidence directory names it. 2: wrong arguments or not Linux.

From a Mac, for a pushed branch (needs a host with 16 GB of free memory):

```bash
FERRYX_BUILD_RAM_FLOOR_GB=16 scripts/build-remote.sh --os linux --ref <branch> all-device-sync -- \
  bash -c 'bun scripts/qa/all-device-sync/run.mjs --evidence "$HOME/.cache/all-device-sync"'
```

## Options

| Option | Effect |
|--------|--------|
| `--evidence DIR` | Required. Emptied first, then holds the report, logs, documents and pictures |
| `--build DIR` | Keeps the built programs there and uses what an earlier run left, if it was built from the same commit's sources. Without it each run builds this checkout |
| `--old-machine a\|b` | That machine runs the build from before the change (`OLD_COMMIT` in `run.mjs`) |
| `--old-commit SHA` | The old build is that of this commit, for example of a release, instead of `OLD_COMMIT` |
| `--new-app` | Only the daemon of that machine is old; its app is this checkout's |
| `--until STAGE` | `phones`, `gate`, `paired`, `takeovers`, `outages`, `handover`, `contention`; without it all ten steps |
| `--rounds N` | Repetitions of `phones`, `takeovers`, `handover` and `contention` (10) |
| `--pace MS` | How long a refused client waits in `contention` before it takes the terminal back (1500) |
| `--successors LIST` | Builds (`new`, `old`, comma separated) that machine A's daemon hands over to, one a round and from the first again; by default the build that machine runs |
| `--cut b` | Fault: desktop B loses its link before step 1. The run must end with exactly that one failure |
| `--lose tab\|session` | Fault: a tab or a session is taken away after the paired stage. The run must fail and call it lost |

## What is compared

- **Lists.** Each desktop's tabs and each phone's sessions: same entries, same order, the name a person
  gave, and for a terminal nobody named the automatic name of its tab. The number behind a repeated
  name is compared for given names only, because a phone lists each pane of a split tab by itself.
  The limit is 2 s on the owner's desktop and 5 s everywhere else. A desktop also marks the pinned tabs.
  Steps 8 to 10 move a pane to another tab, reorder the tabs and pin one, each by both desktops; a
  phone only lists the sessions.
- **Work.** Every tab and session a document ever held stays in a document, and the session runs,
  until the run closes it. No session is in two panes.
- **Content.** A word printed in each session shows on every client that lists it, for a desktop also
  in the pixels of the X screen. `outages` and `handover` compare numbered lines instead: none
  missing without a notice, none twice.
- **Prompt.** After each content comparison, a phone takes each terminal and desktop B takes it
  back; the whole last prompt line on B is then the one desktop A shows.
- **Return.** Desktop A no longer calls machine B offline 25 s after its link is back.
- **Isolation.** No connection leaves the host, and no process or directory of the run remains.

## With a machine of an older build

The plan promises that no tab or session is lost, and that the newer machine, and the phones of a
newer owner, agree with the documents once the window regains focus and 60 s passed since its last
full pass. The run focuses each window anew every 5 s and waits up to 90 s for that. What the old
desktop shows, and what phones of an old owner list, is written to `information` in the report and
fails nothing; what such a phone does list it must also show. Steps 8 to 10 are not played.

## Files

`run.mjs` reads the options, builds and cleans up. `setup.sh` finds or installs the host's tools and
stops with the name of a missing one when it may not install. `scenario.mjs` holds the machines and
the steps, `clients.mjs` the desktop and the phone page, `compare.mjs` the comparisons,
`screen.mjs` the pixels, `processes.mjs` the network gate and what was started.
`service-manager/` stands in for systemd in `handover`.

Directories of the run are `~/.cache/all-device-sync-run-<id>` and `/tmp/ads-<id>`; one that touches a
directory of the installed app is refused. Unit tests: `bun test scripts/qa/all-device-sync`.
