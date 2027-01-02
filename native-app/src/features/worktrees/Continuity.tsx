import { useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { ErrorNote, Loading, space, Text } from "../../ui";
import { restoreSession } from "./sessionActions";
import type { SessionEntry } from "./shared";
import { type Place, type SessionTarget, targetOf } from "./target";
import { useWorktrees } from "./WorktreesProvider";

type Props = { place: Place; session: SessionEntry; onRestored: (target: SessionTarget) => void };

/** What an interruption of the computer did to the session, and the way to start it again. */
export function Continuity({ place, session, onRestored }: Props) {
  const { fleet } = useWorktrees();
  const [failure, setFailure] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const say = strings.sessions;
  const state = session.continuity?.state ?? "none";
  const shown = useRef(true);
  useEffect(() => {
    shown.current = true;
    return () => {
      shown.current = false;
    };
  }, []);
  useEffect(() => setFailure(null), [session.sessionId, state]);

  const restore = async () => {
    const { section } = place;
    const computer = fleet.computer(section.key);
    if (!computer) return setFailure(say.restoreFailed.unreachable(section.name));
    setBusy(true);
    try {
      const result = await restoreSession(computer, section.name, session);
      // The person went on to another session meanwhile.
      if (!shown.current) return;
      if (result.ok) onRestored(targetOf(place, result.value));
      else setFailure(result.message);
    } finally {
      if (shown.current) setBusy(false);
    }
  };

  switch (busy ? "restoring" : state) {
    case "none":
      return null;
    case "restoring":
      return <View style={styles.notice}><Loading label={say.restoring} inline /></View>;
    case "restored":
      return <Text testID="restored" variant="caption" color="textSecondary" style={styles.quiet}>{say.restored}</Text>;
    case "interrupted":
    case "failed":
      return <View style={styles.notice}><ErrorNote message={failure ?? say.interrupted} action={{ label: say.restore, onPress: () => void restore() }} /></View>;
  }
}

const styles = StyleSheet.create({
  notice: { padding: space.l },
  quiet: { paddingHorizontal: space.l, paddingVertical: space.s },
});
