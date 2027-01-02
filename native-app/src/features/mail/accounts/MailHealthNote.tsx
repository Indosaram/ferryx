import { View } from "react-native";

import { strings } from "../../../strings";
import { space, Status, Text } from "../../../ui";
import { useMailHealth } from "../data";

/** What is different from normal: no network, a server that is away, changes that wait, an index being built. */
export function MailHealthNote() {
  const { network, pendingChanges, indexing } = useMailHealth();
  const say = strings.mail.health;
  if (network === "online" && !indexing) return null;
  return (
    <View accessibilityLiveRegion="polite" style={{ paddingHorizontal: space.l, gap: space.xs }}>
      {network === "online" ? null : <Status kind="offline" label={say[network]} />}
      {network !== "online" && pendingChanges > 0 ? <Text variant="caption" color="textSecondary">{say.pending(pendingChanges)}</Text> : null}
      {indexing ? <Text variant="caption" color="textSecondary">{say.indexing(indexing.completed, indexing.total)}</Text> : null}
    </View>
  );
}
