import { randomUUID } from "expo-crypto";
import { useCallback, useEffect, useRef, useState } from "react";

import type { Clock } from "../../../connection/types";
import { strings } from "../../../strings";
import { haptic } from "../../../ui";
import type { ChatLane } from "../transcript/contract";
import { canonicalReferenceRegistryId, referenceNativeKindFromRegistryId, referenceNativeKindIsNative, referenceTargetKey, STOP_ARM_MS } from "./shared";
import { isUnknown, post } from "./wire";

/** One at a time for a session: a second interrupt opens the history of some agents. */
const stopping = new Set<string>();

const canStop = (agentType: string | null | undefined) => !!agentType && referenceNativeKindIsNative(referenceNativeKindFromRegistryId(canonicalReferenceRegistryId(agentType)));

/** Asks the agent to end its turn. Null when the computer took it, else what to tell the person. */
export async function stopTurn(lane: ChatLane): Promise<string | null> {
  const say = strings.chatWriting;
  const { target, session } = lane;
  if (!target) return say.refusals.noTarget;
  if (!canStop(session.agentType)) return say.stopRefused;
  const key = referenceTargetKey(target);
  if (stopping.has(key)) return null;
  stopping.add(key);
  const reply = await post(lane, "stop", { requestId: randomUUID(), params: { capability: "providerInterrupt" } });
  stopping.delete(key);
  if (reply.ok) return null;
  return isUnknown(reply) ? say.stopUnknown : say.stopFailed;
}

/** Stop takes two presses: the first arms it for a moment. */
export function useStopping(current: () => ChatLane, running: boolean, clock: Clock, onProblem: (problem: string | null) => void) {
  const [armed, setArmed] = useState(false);
  const cancel = useRef(() => {});
  const disarm = useCallback(() => {
    cancel.current();
    setArmed(false);
  }, []);
  useEffect(() => {
    if (!running) disarm();
    return disarm;
  }, [running, disarm]);
  const press = useCallback(() => {
    if (!armed) {
      haptic("select");
      setArmed(true);
      cancel.current = clock.after(STOP_ARM_MS, () => setArmed(false));
      return;
    }
    disarm();
    haptic("commit");
    void stopTurn(current()).then(onProblem);
  }, [armed, clock, current, disarm, onProblem]);
  return { armed, press };
}
