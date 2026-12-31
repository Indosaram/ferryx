import {
  AndroidHaptics,
  ImpactFeedbackStyle,
  impactAsync,
  NotificationFeedbackType,
  notificationAsync,
  performAndroidHapticsAsync,
  selectionAsync,
} from "expo-haptics";
import { Platform } from "react-native";

const IOS = {
  select: selectionAsync,
  commit: () => impactAsync(ImpactFeedbackStyle.Light),
  success: () => notificationAsync(NotificationFeedbackType.Success),
  warning: () => notificationAsync(NotificationFeedbackType.Warning),
  error: () => notificationAsync(NotificationFeedbackType.Error),
};

// Android's named effects follow the user's touch feedback setting; a plain vibration does not.
const ANDROID = {
  select: AndroidHaptics.Clock_Tick,
  commit: AndroidHaptics.Virtual_Key,
  success: AndroidHaptics.Confirm,
  warning: AndroidHaptics.Long_Press,
  error: AndroidHaptics.Reject,
} as const;

export type Haptic = keyof typeof IOS;

/**
 * `select`: one of several values was picked. `commit`: something was sent or a gesture took hold.
 * The others report how work ended. An ordinary button press has none.
 */
export function haptic(kind: Haptic): void {
  void (Platform.OS === "android" ? performAndroidHapticsAsync(ANDROID[kind]) : IOS[kind]());
}
