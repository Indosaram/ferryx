import { type NativeModule, requireNativeModule } from "expo";

/** "ask": the system has not asked the person yet. "denied": only its settings can change it. */
export type PushPermission = "granted" | "denied" | "ask";
/** `sandbox`: an APNs token of a development build works only at Apple's test service. */
export type PushToken = { token: string; sandbox: boolean };
/** `grant` names the computer that sent the alert, or is empty. `url` is not checked yet. */
export type PushTap = { url: string; grant: string };

type Events = { token: () => void; tap: () => void; captured: (state: { captured: boolean }) => void };

declare class FerryxPush extends NativeModule<Events> {
  /** Null when this build cannot receive alerts: an Android app without Firebase. */
  readonly provider: "apns" | "fcm" | null;
  permission(): Promise<PushPermission>;
  /** Shows the question of the system, if it was not asked yet. Only after a tap. */
  askPermission(): Promise<PushPermission>;
  token(): Promise<PushToken>;
  /** The 32-byte key alerts for `grant` are sealed with, as base64url; made on first use. */
  ensureSealKey(grant: string): Promise<string>;
  /** For a key that is new to the computer, which then counts its alerts from 1 again. */
  resetLedger(grant: string): Promise<void>;
  forgetSealKey(grant: string): Promise<void>;
  /** The last tap, once. Ask after the "tap" event, and at the start for the tap that started the app. */
  takeTap(): Promise<PushTap | null>;
  /** The screen is recorded or mirrored. Android does not say. */
  captured(): Promise<boolean>;
  /** The notification settings of this app. */
  openSettings(): Promise<void>;
}

export const push = requireNativeModule<FerryxPush>("FerryxPush");
export type Push = Pick<FerryxPush, keyof FerryxPush>;
