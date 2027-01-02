import { useCallback, useEffect, useRef, useState } from "react";

import type {
  ClassifiedMarkdownLink,
  DecisionFocus,
  DeepLinkDeps,
  DeepLinkPanel,
  ParsedDeepLink,
  ParsedFileLink,
} from "./types";

export const DECISION_FOCUS_TTL_MS = 10_000;
export const MAX_LINE_U32 = 0xffff_ffff;

const EXTERNAL_PROTOCOL = /^(?:https?:|mailto:|tel:)/i;
const BLOCKED_SCHEME =
  /^(?:javascript|vbscript|data|blob|about|ftp|ftps|ssh|git|ws|wss|chrome|edge|safari|vscode|cursor|sms|irc|ircs|xmpp):/i;
const CONTROL_CHAR_REGEX = /[\u0000-\u001f\u007f-\u009f]/;
const WINDOWS_DRIVE_PREFIX = /^[A-Za-z]:[\\/]/;
const WINDOWS_FILE_URL_DRIVE = /^\/[A-Za-z]:[\\/]/;
const GENERIC_SCHEME = /^[A-Za-z][A-Za-z0-9+.-]*:/;
const IPV4_OR_NUMERIC_PORT = /^(?:\d{1,3}(?:\.\d{1,3}){3}|\d+):\d+$/;
const HASH_LINE_PATTERN = /#L?(\d+)(?:C\d+)?(?:-L?\d+(?:C\d+)?)?$/i;
const COLON_LINE_PATTERN = /:(\d+)(?::(\d+))?$/;

const EXTENSIONLESS_FILENAMES = new Set([
  "Makefile",
  "Dockerfile",
  "Jenkinsfile",
  "Procfile",
  "Vagrantfile",
  "Gemfile",
  "Rakefile",
  "Brewfile",
  "README",
  "LICENSE",
  "CHANGELOG",
  "CONTRIBUTING",
  "OWNERS",
  "CODEOWNERS",
]);

// CHECK: Contract notes HOST_LIKE_TLDS blocked valid bare filenames like `.io`, `.kr`, `.dev`,
// `.app`, `.ai`, `.co`, `.me`, `.de` from `:line` parsing. Keeping only classic web-host TLDs
// here so source/config files with those extensions still parse; confirm exact list with backend/web.
const HOST_ONLY_TLDS = new Set(["com", "org", "net", "edu", "gov"]);

function hasDisallowedControlOrBidi(value: string): boolean {
  for (const char of value) {
    const code = char.codePointAt(0);
    if (code === undefined) return true;
    if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) return true;
    if (
      code === 0x200e ||
      code === 0x200f ||
      (code >= 0x202a && code <= 0x202e) ||
      (code >= 0x2066 && code <= 0x2069)
    ) {
      return true;
    }
  }
  return false;
}

export function isThreadId(value: string): boolean {
  // CHECK: Original contract logic allowed `isThreadId("") === true`. Rejecting empty thread IDs.
  if (value.length === 0) return false;
  if (value.trim() !== value) return false;
  return !hasDisallowedControlOrBidi(value);
}

export function isSessionRef(value: string): boolean {
  const colon = value.indexOf(":");
  if (colon <= 0 || colon >= value.length - 1) return false;
  // CHECK: Original contract only checked colon position, allowing whitespace/control/bidi chars.
  // Applying the same character safety checks as `isThreadId`.
  if (value.trim() !== value) return false;
  if (/\s/.test(value)) return false;
  return !hasDisallowedControlOrBidi(value);
}

export function parseDeepLinkUrl(raw: string, origin: string): ParsedDeepLink | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }
  if (url.origin !== origin) return null;

  const hash = url.hash;
  if (hash === "#/supervisor" || hash.startsWith("#/supervisor?")) {
    const queryIndex = hash.indexOf("?");
    const hashParams = new URLSearchParams(queryIndex >= 0 ? hash.slice(queryIndex + 1) : "");
    const session = hashParams.get("session");
    return {
      panel: "decision",
      sessionRef: session !== null && isSessionRef(session) ? session : null,
    };
  }

  const panel = url.searchParams.get("panel");
  if (panel === "decision" || panel === "session") {
    const session = url.searchParams.get("session");
    return {
      panel,
      sessionRef: session !== null && isSessionRef(session) ? session : null,
    };
  }

  if (panel === "chat") {
    const threadParam = url.searchParams.get("thread");
    if (threadParam !== null) {
      return isThreadId(threadParam)
        ? { panel: "chat", sessionRef: null, threadId: threadParam }
        : null;
    }

    const sessionParam = url.searchParams.get("session");
    if (sessionParam === null || !isSessionRef(sessionParam)) return null;

    const messageParam = url.searchParams.get("message");
    // CHECK: Original contract collapsed empty `message=` into `pane:<session>/` because
    // `isThreadId("")` returned true. If message is present, validate it is non-empty and safe.
    if (messageParam !== null && !isThreadId(messageParam)) return null;

    const normalized = `pane:${sessionParam}/${messageParam ?? ""}`;
    return isThreadId(normalized)
      ? { panel: "chat", sessionRef: null, threadId: normalized }
      : null;
  }

  return null;
}

export function decisionForFocus(
  focus: DecisionFocus | null,
  panel: DeepLinkPanel,
  cardRefs: readonly string[],
): string | null {
  if (!focus || focus.sessionRef === null) return null;
  // CHECK: Original `decisionForFocus` ignored `focus.panel`, allowing `decision` and `session`
  // panels to consume each other's focus. Enforcing exact panel match here.
  if (focus.panel !== panel) return null;
  return cardRefs.includes(focus.sessionRef) ? focus.sessionRef : null;
}

export function withFocusedRowFirst<Row extends { readonly sessionRef: string }>(
  rows: readonly Row[],
  focusedSessionRef: string | null,
): readonly Row[] {
  if (focusedSessionRef === null) return rows;
  const at = rows.findIndex((row) => row.sessionRef === focusedSessionRef);
  if (at <= 0) return rows;
  const target = rows[at];
  if (target === undefined) return rows;
  return [target, ...rows.slice(0, at), ...rows.slice(at + 1)];
}

export interface UseDecisionDeepLinkOptions {
  readonly origin: string;
  readonly armed: boolean;
  readonly deps: DeepLinkDeps;
  readonly onLink?: (focus: DecisionFocus) => void;
  readonly onExpire?: (focus: DecisionFocus) => void;
  readonly onBridgeError?: (error: unknown) => void;
}

export interface UseDecisionDeepLinkResult {
  readonly focus: DecisionFocus | null;
  readonly acknowledge: (seq: number) => void;
}

export function useDecisionDeepLink({
  origin,
  armed,
  deps,
  onLink,
  onExpire,
  onBridgeError,
}: UseDecisionDeepLinkOptions): UseDecisionDeepLinkResult {
  const seqRef = useRef(0);
  const onLinkRef = useRef(onLink);
  onLinkRef.current = onLink;
  const onExpireRef = useRef(onExpire);
  onExpireRef.current = onExpire;
  const onBridgeErrorRef = useRef(onBridgeError);
  onBridgeErrorRef.current = onBridgeError;
  const depsRef = useRef(deps);
  depsRef.current = deps;

  const [focus, setFocus] = useState<DecisionFocus | null>(null);

  const acknowledge = useCallback((seq: number) => {
    setFocus((current) => (current && current.seq === seq ? null : current));
  }, []);

  useEffect(() => {
    let active = true;
    const followedUrls = new Set<string>();

    const follow = (raw: unknown): void => {
      if (!active || typeof raw !== "string") return;
      // CHECK: Original code skipped `captureMailLink` for the initial URL. Checking it uniformly
      // for initial, queued, and live URLs.
      if (depsRef.current.captureMailLink(raw)) return;
      const parsed = parseDeepLinkUrl(raw, origin);
      if (!parsed) return;
      followedUrls.add(raw);
      seqRef.current += 1;
      const next: DecisionFocus = { ...parsed, seq: seqRef.current };
      setFocus(next);
      onLinkRef.current?.(next);
      depsRef.current.clearConsumedDeepLink?.();
    };

    // Ordering rule: subscribe to live events before draining cold-launch queue or IPC bridge.
    const unsubscribe = depsRef.current.subscribeNativeOpenUrl((url) => {
      follow(url);
    });

    const initialUrl = depsRef.current.getInitialUrl();
    if (initialUrl !== null) {
      followedUrls.add(initialUrl);
      follow(initialUrl);
    }

    const pending = depsRef.current.drainPendingOpenUrls();
    for (const url of pending) {
      if (typeof url === "string") {
        followedUrls.add(url);
      }
      follow(url);
    }

    void depsRef.current
      .takePendingNotificationUrl()
      .then((url) => {
        if (!active || typeof url !== "string" || followedUrls.has(url)) return;
        followedUrls.add(url);
        follow(url);
      })
      .catch((error: unknown) => {
        // CHECK: Original code silently swallowed bridge errors via `.catch(() => {})`.
        // Forwarding to optional `onBridgeError` callback so native callers can surface/log it.
        if (active) onBridgeErrorRef.current?.(error);
      });

    return () => {
      active = false;
      unsubscribe();
    };
  }, [origin]);

  useEffect(() => {
    // CHECK: Expiry pauses while `armed === false` (signed out). Contract does not specify
    // whether offline state should also pause expiry; caller may fold offline into `armed` if desired.
    if (!focus || !armed) return;
    const timer = setTimeout(() => {
      onExpireRef.current?.(focus);
      acknowledge(focus.seq);
    }, DECISION_FOCUS_TTL_MS);
    return () => clearTimeout(timer);
  }, [focus, armed, acknowledge]);

  return { focus, acknowledge };
}

export interface UseFocusedDecisionOptions {
  readonly focus: DecisionFocus | null;
  readonly panel: DeepLinkPanel;
  readonly cardRefs: readonly string[];
  readonly acknowledge: (seq: number) => void;
}

export interface UseFocusedDecisionResult {
  readonly targetSessionRef: string | null;
  readonly done: (renderedRefs?: ReadonlySet<string>) => boolean;
}

export function useFocusedDecision({
  focus,
  panel,
  cardRefs,
  acknowledge,
}: UseFocusedDecisionOptions): UseFocusedDecisionResult {
  const latestRefs = useRef(cardRefs);
  latestRefs.current = cardRefs;

  const targetSessionRef = decisionForFocus(focus, panel, cardRefs);
  const seq = focus?.seq;
  const panelOnly = focus !== null && focus.panel === panel && focus.sessionRef === null;

  useEffect(() => {
    if (panelOnly && seq !== undefined) {
      acknowledge(seq);
    }
  }, [panelOnly, seq, acknowledge]);

  const done = useCallback(
    (renderedRefs?: ReadonlySet<string>): boolean => {
      if (targetSessionRef === null || seq === undefined) return false;
      if (!latestRefs.current.includes(targetSessionRef)) return false;
      // CHECK: Web used DOM `querySelectorAll("[data-session-ref]")`. On React Native, callers
      // can pass the set of laid-out/rendered sessionRefs from `onLayout` if render verification is required.
      if (renderedRefs && !renderedRefs.has(targetSessionRef)) return false;
      acknowledge(seq);
      return true;
    },
    [targetSessionRef, seq, acknowledge],
  );

  return { targetSessionRef, done };
}

function decodePercentTolerant(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function parseLineNumber(raw: string | undefined): number | undefined {
  if (raw === undefined) return undefined;
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > MAX_LINE_U32) return undefined;
  return parsed;
}

function isBareFileStem(candidate: string): boolean {
  if (candidate.length === 0) return false;
  if (EXTENSIONLESS_FILENAMES.has(candidate)) return true;
  // CHECK: Original `DOTFILE_STEM` was ASCII-only (`/^\.[A-Za-z0-9][A-Za-z0-9._-]*$/`), rejecting
  // Korean/non-ASCII bare dotfiles. Allowing non-whitespace Unicode characters after leading `.`.
  if (candidate.startsWith(".") && candidate.length > 1 && !/[\s/\\:]/.test(candidate)) {
    return true;
  }
  const dot = candidate.lastIndexOf(".");
  if (dot <= 0 || dot === candidate.length - 1) return false;
  const ext = candidate.slice(dot + 1).toLowerCase();
  if (HOST_ONLY_TLDS.has(ext)) return false;
  return !/[\s/\\:]/.test(ext);
}

export function parseFileLinkHref(rawHref: string): ParsedFileLink | null {
  const trimmed = rawHref.trim();
  if (trimmed.length === 0 || CONTROL_CHAR_REGEX.test(trimmed)) return null;
  if (trimmed.startsWith("#") || trimmed.startsWith("?")) return null;
  if (EXTERNAL_PROTOCOL.test(trimmed) || BLOCKED_SCHEME.test(trimmed)) return null;
  if (trimmed.startsWith("//") || trimmed.startsWith("\\\\") || trimmed.startsWith("/\\")) {
    return null;
  }

  let working = trimmed;
  let isFileUrl = false;

  if (/^file:/i.test(working)) {
    if (!/^file:\/\//i.test(working)) return null;
    isFileUrl = true;
    const withoutScheme = working.slice("file://".length);
    const slashIndex = withoutScheme.indexOf("/");
    if (slashIndex < 0) return null;
    const host = withoutScheme.slice(0, slashIndex).toLowerCase();
    if (host !== "" && host !== "localhost") return null;
    working = withoutScheme.slice(slashIndex);
  }

  if (working.includes("?")) return null;

  let hashLine: number | undefined;
  const hashIndex = working.indexOf("#");
  if (hashIndex >= 0) {
    const hashPart = working.slice(hashIndex);
    const hashMatch = HASH_LINE_PATTERN.exec(hashPart);
    if (!hashMatch) return null;
    hashLine = parseLineNumber(hashMatch[1]);
    if (hashLine === undefined) return null;
    working = working.slice(0, hashIndex);
  }

  let colonLine: number | undefined;
  if (!WINDOWS_DRIVE_PREFIX.test(working) || working.indexOf(":", 2) >= 0) {
    const colonMatch = COLON_LINE_PATTERN.exec(working);
    if (colonMatch) {
      const candidateWithoutLine = working.slice(0, colonMatch.index);
      if (IPV4_OR_NUMERIC_PORT.test(working)) return null;
      const parsedColon = parseLineNumber(colonMatch[1]);
      if (parsedColon === undefined) return null;
      colonLine = parsedColon;
      working = candidateWithoutLine;
    }
  }

  if (!isFileUrl && !WINDOWS_DRIVE_PREFIX.test(working) && GENERIC_SCHEME.test(working)) {
    return null;
  }

  let decoded = decodePercentTolerant(working);
  if (isFileUrl && WINDOWS_FILE_URL_DRIVE.test(decoded)) {
    decoded = decoded.slice(1);
  }
  if (
    decoded.length === 0 ||
    CONTROL_CHAR_REGEX.test(decoded) ||
    decoded.startsWith("//") ||
    decoded.startsWith("\\\\") ||
    decoded.startsWith("/\\") ||
    decoded.includes("?")
  ) {
    return null;
  }

  const hasSeparator = decoded.includes("/") || decoded.includes("\\");
  if (!hasSeparator && !isBareFileStem(decoded)) return null;

  const line = colonLine ?? hashLine;
  return line === undefined ? { path: decoded } : { path: decoded, line };
}

export function classifyMarkdownHref(rawHref: string): ClassifiedMarkdownLink {
  const trimmed = rawHref.trim();
  if (trimmed.length === 0 || CONTROL_CHAR_REGEX.test(trimmed) || BLOCKED_SCHEME.test(trimmed)) {
    // CHECK: Original `MarkdownLink` fell through to `<a href={href}>` for unsafe schemes
    // (`javascript:`, `vbscript:`, `data:`, etc.). Explicitly blocking them here.
    return { kind: "blocked", rawHref };
  }
  if (EXTERNAL_PROTOCOL.test(trimmed)) {
    return { kind: "external", url: trimmed };
  }
  const fileTarget = parseFileLinkHref(trimmed);
  if (fileTarget !== null) {
    return { kind: "file", target: fileTarget };
  }
  return { kind: "blocked", rawHref };
}
