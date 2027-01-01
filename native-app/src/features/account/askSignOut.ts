import { Alert } from "react-native";

import { strings } from "../../strings";
import { haptic } from "../../ui";

/** Asks before unsent texts go with the account. Every way to sign out leads through it. */
export function askSignOut(signOut: () => Promise<void>): void {
  const say = strings.account;
  const confirmed = () => {
    haptic("warning");
    signOut().catch(() => Alert.alert(say.signOutFailed, say.signOutFailedDetail));
  };
  Alert.alert(say.signOutQuestion, say.signOutDetail, [
    { text: say.cancel, style: "cancel" },
    { text: say.signOut, style: "destructive", onPress: confirmed },
  ]);
}
