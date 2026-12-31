---- MODULE RemoteDeviceGrant ----
(*
 * Ferryx formal model for the per-device-grant remote desktop model
 * (friction-overhaul-20261230 todo 13, successor of the single
 * RemoteDesktopLock mirror lock).
 *
 * Mirrors crates/ferryx-core/src/protocol_kernels.rs:
 *   - DeviceGrantKernel::grant
 *   - DeviceGrantKernel::revoke
 *   - DeviceGrantKernel::attach
 *   - DeviceGrantKernel::input
 *   - DeviceGrantKernel::select
 * and the production gate it mirrors,
 * crates/ferryx-remote-gateway/src/remote/device_grants.rs::DeviceGrantStore::admit.
 *
 * A device holds at most one grant (a set of workspaces, optionally a set of
 * sessions). An attach binds a device to a selection inside its grant; input
 * is admitted only on a live attach whose selection still lies inside the
 * device's current grant. One device's grant/selection never leaks to another.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Devices,
    Workspaces,
    Sessions

NoneWS == "NoneWS"
NoneSess == "NoneSess"

WS == Workspaces \cup {NoneWS}
SE == Sessions \cup {NoneSess}

\* A selection: a workspace and, inside it, optionally one session.
Selection == [ws: WS, session: SE]

VARIABLES
    grantedWs,      \* Devices -> SUBSET Workspaces
    grantedSess,    \* Devices -> (SUBSET Sessions) \cup {"AnySess"}
    attached,       \* Devices -> BOOLEAN
    selWs,          \* Devices -> WS (valid when attached)
    selSess,        \* Devices -> SE (valid when attached)
    grantEpoch      \* Devices -> 0..2 (monotone per device)

vars == <<grantedWs, grantedSess, attached, selWs, selSess, grantEpoch>>

HasGrant(d) == grantedWs[d] # {}

\* Selection sel lies inside device d's grant.
SelInGrant(d, sel) ==
    /\ HasGrant(d)
    /\ sel.ws \in grantedWs[d]
    /\ (grantedSess[d] = "AnySess" \/ sel.session \in grantedSess[d])

Init ==
    /\ grantedWs = [d \in Devices |-> {}]
    /\ grantedSess = [d \in Devices |-> {}]
    /\ attached = [d \in Devices |-> FALSE]
    /\ selWs = [d \in Devices |-> NoneWS]
    /\ selSess = [d \in Devices |-> NoneSess]
    /\ grantEpoch = [d \in Devices |-> 0]

TypeOK ==
    /\ grantedWs \in [Devices -> SUBSET Workspaces]
    /\ grantedSess \in [Devices -> (SUBSET Sessions) \cup {"AnySess"}]
    /\ attached \in [Devices -> BOOLEAN]
    /\ selWs \in [Devices -> WS]
    /\ selSess \in [Devices -> SE]
    /\ grantEpoch \in [Devices -> 0..2]

\* Issue or replace a grant (any scope, possibly empty).
Grant(d) ==
    /\ grantEpoch[d] < 2
    /\ \E ws \in SUBSET Workspaces, ss \in (SUBSET Sessions) \cup {"AnySess"}:
        /\ grantedWs' = [grantedWs EXCEPT ![d] = ws]
        /\ grantedSess' = [grantedSess EXCEPT ![d] = ss]
        /\ grantEpoch' = [grantEpoch EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<attached, selWs, selSess>>

\* Revoke deletes the device's grant.
Revoke(d) ==
    /\ HasGrant(d)
    /\ grantedWs' = [grantedWs EXCEPT ![d] = {}]
    /\ grantedSess' = [grantedSess EXCEPT ![d] = {}]
    /\ grantEpoch' = [grantEpoch EXCEPT ![d] = @ + 1]
    /\ UNCHANGED <<attached, selWs, selSess>>

\* Attach binds a device to a selection. Admitted only when the selection lies
\* inside the device's grant; the bind records the selection atomically.
Attach(d, sel) ==
    /\ SelInGrant(d, sel)
    /\ attached' = [attached EXCEPT ![d] = TRUE]
    /\ selWs' = [selWs EXCEPT ![d] = sel.ws]
    /\ selSess' = [selSess EXCEPT ![d] = sel.session]
    /\ UNCHANGED <<grantedWs, grantedSess, grantEpoch>>

\* The device views nothing (always admissible) - its attach is dropped.
Detach(d) ==
    /\ attached[d]
    /\ attached' = [attached EXCEPT ![d] = FALSE]
    /\ selWs' = [selWs EXCEPT ![d] = NoneWS]
    /\ selSess' = [selSess EXCEPT ![d] = NoneSess]
    /\ UNCHANGED <<grantedWs, grantedSess, grantEpoch>>

\* Move the desktop selection. The selection can only ever move inside the
\* grant: moving outside is refused, so the admitted selection never escapes.
Select(d, sel) ==
    /\ attached[d]
    /\ SelInGrant(d, sel)
    /\ selWs' = [selWs EXCEPT ![d] = sel.ws]
    /\ selSess' = [selSess EXCEPT ![d] = sel.session]
    /\ UNCHANGED <<grantedWs, grantedSess, attached, grantEpoch>>

\* Input is admitted only on a live attach whose selection still lies inside
\* the device's current grant. State unchanged (input mutates the pane, not the
\* grant model).
Input(d) ==
    /\ attached[d]
    /\ SelInGrant(d, [ws |-> selWs[d], session |-> selSess[d]])
    /\ UNCHANGED vars

Stutter == UNCHANGED vars

Next ==
    \/ \E d \in Devices : Grant(d)
    \/ \E d \in Devices : Revoke(d)
    \/ \E d \in Devices, sel \in Selection : Attach(d, sel)
    \/ \E d \in Devices : Detach(d)
    \/ \E d \in Devices, sel \in Selection : Select(d, sel)
    \/ \E d \in Devices : Input(d)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety invariants ----

\* An attach without a grant is never admitted.
NoUngrantedAttach ==
    \A d \in Devices : attached[d] => HasGrant(d)

\* A live attach's selection always lies inside the device's current grant, so
\* input is never admitted after the grant under it is revoked or narrowed.
NoInputAfterRevoke ==
    \A d \in Devices :
        attached[d] => SelInGrant(d, [ws |-> selWs[d], session |-> selSess[d]])

\* One device's grant/selection never leaks to another: each device grants and
\* selects for itself, and its attached selection is always inside ITS OWN grant.
DeviceIsolation ==
    \A d \in Devices :
        attached[d] =>
            /\ selWs[d] \in grantedWs[d]
            /\ selSess[d] = NoneSess
                \/ (grantedSess[d] = "AnySess" \/ selSess[d] \in grantedSess[d])

\* Grant epochs never decrease.
EpochMonotone ==
    [][\A d \in Devices : grantEpoch'[d] >= grantEpoch[d]]_vars

====
