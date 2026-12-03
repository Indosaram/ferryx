// The slice of Maho's settings models the Mail panes read.

export interface PaneDefinition {
  readonly key: string;
  readonly title: string;
  readonly navTitle: string;
}

export interface SettingValue {
  readonly key: string;
  readonly value: string;
}

export enum MailNotificationPermission {
  kNotDetermined,
  kPromptPending,
  kDenied,
  kGranted,
  kUnsupported,
}

export enum MailBehaviorUpdateStatus {
  kApplied,
  kConflict,
  kRejected,
  kInvalid,
}

export interface MailBehaviorSnapshot {
  readonly version: number;
  readonly revision: bigint;
  readonly valueJson: string;
  readonly notificationPermission: MailNotificationPermission;
}

export interface MailBehaviorUpdateResult {
  readonly status: MailBehaviorUpdateStatus;
  readonly snapshot: MailBehaviorSnapshot;
}
