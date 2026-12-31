# Behavior added after the inventory

Rows for commits to the old app after 9fc1c6c8f. Lines are those of commit 23e2dbced.

| ID | Screen | Behavior | Source | Platform | Reachability |
|---|---|---|---|---|---|
| DR-01 | Worktree list | Reordering worktrees on the computer moves them to the same places in the phone's list at once | ui/src/remote/useRemoteSidebarModel.ts:349; ui/src/remote/supervisorPanel/panelModel.ts:123 | iOS+Android | reachable |
| DR-02 | Worktree list | Opening or refreshing the list shows the worktree order saved on the computer | ui/src/remote/remoteSidebarSource.ts:529 | iOS+Android | reachable |
| DR-03 | Worktree list | An older order that arrives late leaves the project's current order unchanged | ui/src/remote/supervisorPanel/panelModel.ts:58; ui/src/remote/supervisorPanel/panelModel.ts:63 | iOS+Android | reachable |
| DR-04 | Worktree list | Worktrees missing from the saved order stay after the ordered ones, in their previous relative order | ui/src/remote/supervisorPanel/panelModel.ts:127 | iOS+Android | reachable |
| DR-05 | Worktree list | A project spread over several computers lists its worktrees computer by computer, each in its own saved order | ui/src/remote/supervisorPanel/panelModel.ts:78; ui/src/remote/supervisorPanel/panelModel.ts:86 | iOS+Android | reachable |
