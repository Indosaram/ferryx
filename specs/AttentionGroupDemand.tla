---- MODULE AttentionGroupDemand ----
(*
 * AttentionGroup one episode deeper: only at three episodes can a demand arrive on top of a
 * completion nobody has seen. One stamp keeps the state space small; frame ordering is
 * AttentionGroup's job.
 *)
EXTENDS AttentionGroup
====
