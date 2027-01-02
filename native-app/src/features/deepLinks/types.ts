export type DeepLinkPanel = "decision" | "session";

export type DeepLinkTargetPanel = DeepLinkPanel | "chat";

export interface ParsedDeepLink {
  readonly panel: DeepLinkTargetPanel;
  readonly sessionRef: string | null;
  readonly threadId?: string;
}

export interface DecisionFocus extends ParsedDeepLink {
  /** Monotonically incremented per link so tapping the same card twice focuses twice. */
  readonly seq: number;
}

export interface DeepLinkCardItem {
  readonly sessionRef: string;
  readonly title: string;
  readonly projectName?: string;
  readonly detail?: string;
  readonly statusKind: "working" | "waiting" | "done" | "failed" | "offline";
  readonly statusLabel: string;
  readonly question?: {
    readonly prompt: string;
    readonly choices: readonly string[];
    readonly recommended?: number;
    readonly answer?: { readonly choice: number; readonly state: "sending" | "sent" };
  };
}

export interface MarkdownLinkItem {
  readonly id: string;
  readonly href: string;
  readonly label?: string;
}

export interface ParsedFileLink {
  readonly path: string;
  readonly line?: number;
}

export type ClassifiedMarkdownLink =
  | { readonly kind: "file"; readonly target: ParsedFileLink }
  | { readonly kind: "external"; readonly url: string }
  | { readonly kind: "blocked"; readonly rawHref: string };

export interface MarkdownLinkActions {
  readonly onOpenFile?: (path: string, line?: number) => void;
  readonly onOpenExternal?: (url: string) => void;
}

/**
 * External/native functions not shown in the shared UI source.
 * Wire these to Expo Linking, notification cold-launch bridge, and mail-link capture.
 */
export interface DeepLinkDeps {
  readonly captureMailLink: (url: string) => boolean;
  readonly getInitialUrl: () => string | null;
  readonly drainPendingOpenUrls: () => readonly unknown[];
  readonly takePendingNotificationUrl: () => Promise<string | null>;
  readonly subscribeNativeOpenUrl: (listener: (url: unknown) => void) => () => void;
  readonly clearConsumedDeepLink?: () => void;
}

export interface DeepLinkTargetScreenProps {
  readonly panel: DeepLinkPanel;
  readonly appOrigin: string;
  readonly status: "loading" | "ready" | "error";
  readonly errorMessage?: string;
  readonly slowLoadingMessage?: string;
  readonly online: boolean;
  /** True when signed in; pauses unclaimed focus TTL while false so sign-in does not eat the link. */
  readonly armed: boolean;
  readonly cards: readonly DeepLinkCardItem[];
  readonly markdownLinks: readonly MarkdownLinkItem[];
  readonly refreshing?: boolean;
  readonly deps: DeepLinkDeps;
  readonly markdownActions?: MarkdownLinkActions;
  readonly onRefresh?: () => void;
  readonly onRetry: () => void;
  readonly onOpenCard: (sessionRef: string) => void;
  readonly onAnswerQuestion?: (sessionRef: string, choice: number) => void;
  readonly onNavigatePanel?: (focus: DecisionFocus) => void;
  readonly onFocusExpired?: (focus: DecisionFocus) => void;
  readonly onBridgeError?: (error: unknown) => void;
}
