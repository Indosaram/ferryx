# Supervisor delivery and backlog

For owners who hand coding work to the Ferryx supervisor. How to talk to it is in
[supervisor/supervisor-chat.md](supervisor/supervisor-chat.md).

## After the work is finished

1. Your checks pass, and a goal that committed changes is reviewed by a separate agent run at its
   exact final commit. A new commit needs a new review.
2. Ferryx delivers it in the mode of the project. It brings the branch up to date with the target
   branch (the one `origin/HEAD` names, else `main`, else `master`), runs the checks on that
   commit, and lands only a commit that passed both the checks and a review.
3. You get one message: delivered, closed without delivering, or waiting for you.

Ferryx does the merge itself. A worker's own merge into the target branch is refused. A worker
whose goal has its own work tree is also refused a commit to the target branch (commit,
cherry-pick, revert, am, a moving reset, or moving the branch ref). In your main checkout it is
refused those commits and resets, and merge, pull and rebase, on any branch; aborting a merge or
rebase off the target branch stays allowed. It is told its work tree as the only place to edit.
`git update-ref --stdin` is refused there too; the worker is told to pass the refs as arguments.
Deliveries in one repository go one at a time, and none runs while everything is stopped.

## The three modes

| Mode | What happens | Choose it when |
| --- | --- | --- |
| local (default) | Moves your local target branch. Nothing is pushed. | You push yourself, or there is no remote. |
| local, then push | Moves the local branch, then pushes it to `origin` without force. | You work directly on the main branch. |
| pull request | Pushes the work branch, opens a pull request, and merges it at the reviewed commit once CI is green on two reads 60 s apart. Needs a signed-in `gh`. | Your repository uses pull requests or CI. |

A repository without any CI check is never merged automatically in pull request mode.
In the two modes that push, do not give a goal a check that fails once its branch is pushed.
Ferryx pushes the branch itself, so no repair could pass that check, and the delivery would come to you.
A change of mode applies to later deliveries only.

## Commands

A command is the whole message, sent by you from chat, the desktop app or the phone.
`<project>` is the project's name. `<goal>` is the id shown in the question or report.

| English | Korean | Does |
| --- | --- | --- |
| `deliver local [for <project>]` | `전달 로컬 [프로젝트 <project>]` | local mode |
| `deliver push [for <project>]` | `전달 푸시 [프로젝트 <project>]` | local, then push |
| `deliver pr [for <project>]` | `전달 pr [프로젝트 <project>]` | pull request mode |
| `deliver default [for <project>]` | `전달 기본 [프로젝트 <project>]` | remove the choice |
| `deliver yes <goal>` / `deliver no <goal>` | `전달 승인 <goal>` / `전달 거절 <goal>` | answer a question |
| `retry delivery <goal>` | `전달 재시도 <goal>` | try again from the start |
| `resend goal <goal>` | `작업 다시 보내기 <goal>` | send a goal whose start was not confirmed again |
| `cancel goal <goal>` | `작업 취소 <goal>` | give up an open goal |
| `backlog` | `백로그` | list the open items |
| `pause backlog` / `resume backlog` | `백로그 일시정지` (or `백로그 멈춰`) / `백로그 재개` | stop or continue automatic starts |

Without `for <project>`, a mode is the default for every project. A project's own choice wins.

## What is asked, and when

| Action | Asked for |
| --- | --- |
| `merge` | before a local landing, and before a pull request is merged |
| `push` and `pr` | before the work branch is pushed and the pull request is opened |

The question names the exact answer to give and survives a restart. To answer in advance, set a
rule: `allow merge`, `allow push`, `allow pr`, each optionally `for <project>`. `deny` closes the
delivery and keeps the branch and worktree, `ask` asks every time, `forget` removes the rule, and
`rules` (`규칙 목록`) lists them. The rule verbs are English only.

## What stops a delivery

Ferryx first tries to fix these itself with a repair task, at most twice per delivery: a merge
conflict with the target, uncommitted changes in the work tree, a failed check, review defects,
and failed CI.

Otherwise, and after the second repair, the message says what stopped it. Fix it, then send
`retry delivery <goal>`.

| Message says | Do this |
| --- | --- |
| uncommitted files would be overwritten (it names them) | commit or move those files |
| commits this goal did not make | put them on the target branch, or merge yourself |
| the starting commit was not recorded | check the branch and merge it yourself |
| no origin remote | add one |
| origin refused the push | check branch protection and your access |
| origin cannot be reached; another git process holds the lock | retry when that is over |
| no CI check | add CI, or merge the pull request yourself |
| draft, review required, changes requested, closed, blocked, unreviewed commit | look at the pull request |
| CI did not finish within 24 hours | look at CI |
| the branch or pull request keeps changing | wait until it is quiet |
| a check Ferryx cannot run; no independent review possible; the repair task failed | fix the named cause |

In push mode your local branch may already hold the change when the push fails; the message says so.
After a delivery, the goal's work tree is removed. One with uncommitted files is kept and named.

## Backlog

Tell the supervisor to queue something, or to do it later or next. Only your own message can add
an item, and each requirement needs a check Ferryx can run. Send one message per item: the worker
receives your whole message.

Queued items start by themselves, priority 0 first (default 2), then oldest. At most 2 backlog
goals are open at once; the panel changes that limit, reorders, cancels, answers and pauses.
Nothing starts while the backlog is paused, everything is stopped, or the day's token limit is
reached. An item is done once its delivery is. A failed goal is tried once more, then the item
waits for your answer.

## When a start is not confirmed

If the hub restarts, or a send ends, before a worker is known to have started, the goal waits in
`delivery_uncertain`. It is not sent again, because the first worker may still be running. You get
one message naming the goal, and its backlog item or delivery shows the same reason.

When more than three are found at once, you get one summary instead, with every goal's id and the titles of the first ten.

The first worker may still be running, so check that first. Then send one of these as the whole
message (inside a longer message it is not a command):

- `resend goal <id>` / `작업 다시 보내기 <id>` sends it again. The item or delivery then goes on.
- `cancel goal <id>` / `작업 취소 <id>` gives it up. A backlog item is closed as cancelled. A
  repair ends its delivery, which `retry delivery <id>` can start again.

## Limits

- **Not reviewed:** goals without commits, and goals without their own work tree on this computer
  (a paired host, a bound terminal pane, a cron fix in the live checkout, automatic work trees
  turned off). They complete as before, and the report says "not reviewed" when files changed.
  Ferryx does not deliver them.
- **The merge refusal is a guard, not a sandbox.** It does not catch a program called by its full
  path, a shell that reorders `PATH`, an agent that takes no environment from Ferryx (a relay or
  terminal agent; `hub status` reports it), or another command with the same effect (a git alias,
  `git commit-tree`, a fetch into the branch, `GIT_DIR` set in the environment).
- **`gh api`:** treated as a merge are the pull request merge (`PUT .../pulls/N/merge`), the branch
  merge (`POST .../merges`), `PATCH`, `POST` and `DELETE` on `.../git/refs/heads/...`, and the
  GraphQL mutations that merge, enqueue, `updateRef` or `createCommitOnBranch`. Reads are not
  held. It does not catch a GraphQL query read from a file, a write to a branch through another
  endpoint (such as the contents API), or an HTTP client other than `gh`.
- **Files left in a work tree:** a delivered tree that holds uncommitted, untracked or ignored files
  is kept, and the files are named. A folder that is ignored as a whole counts as build output and
  is **deleted with the tree**: do not keep your own files in one.
- **Windows has no guard.**
- **Pull request mode is not verified against real GitHub.** It passed with a real agent against a
  stub `gh` and a local origin. Watch the first pull request it delivers.
- **A recovered model error can count as a failed run.** The bundled fap-drivers keeps an error the
  agent already retried and recovered from, so a finished run may be reported as failed and run
  again. Fix: https://github.com/sisyphuslabs/fap-drivers/pull/118, not yet in the pinned version.
- Ferryx never stashes, resets, force pushes, merges with admin rights, deploys or releases, and it
  does not import GitHub issues into the backlog.
