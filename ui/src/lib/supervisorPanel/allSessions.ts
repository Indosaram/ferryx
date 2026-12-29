import { groupOf, isDemandLive } from "./sessionAttention";
import { localized } from "../../mail/app/i18n/language";

const ROW_STATUS = localized({
  en: { failed: "Failed", waiting: "Waiting", retrying: "Retrying", unknown: "status unknown" },
  ko: { failed: "실패", waiting: "대기", retrying: "재시도 중", unknown: "상태 알 수 없음" },
});
import type { FleetSession, PanelSnapshot, SessionRef } from "./contract";
import type { PanelView } from "./model";
import { elapsedSince } from "./timeFormat";
import type { GlyphState } from "../../components/supervisorPanel/types";

export type SessionBucket = "waiting" | "running" | "finished";
export type SessionFilter = "all" | "waiting" | "running";

export interface UnifiedSessionItem {
  readonly sessionRef: SessionRef;
  readonly title: string;
  readonly hostLabel: string;
  readonly detail: string;
  readonly statusLabel: string | null;
  readonly glyph: GlyphState;
  readonly bucket: SessionBucket;
  readonly retrying: boolean;
  readonly age: string | null;
}

const shortAge = elapsedSince;

function shortPathTail(cwd: string): string {
  const parts = cwd.replace(/\\/g, "/").split("/").filter(Boolean);
  if (parts.length === 0) return "";
  if (parts.length === 1) return parts[0] ?? "";
  return `${parts[parts.length - 2]}/${parts[parts.length - 1]}`;
}

/** Many rows share a title, so what tells them apart comes before the computer name a phone cuts off. */
function rowDetail(hostLabel: string, pathTail: string, age: string | null): string {
  return [pathTail, age, hostLabel].filter(Boolean).join(" · ");
}

export function buildAllSessionsList(
  snapshot: PanelSnapshot,
  view: PanelView,
  nowMs: number,
): UnifiedSessionItem[] {
  const decisionSet = new Set(view.decisions.map((d) => d.sessionRef));
  const handlingByRef = new Map(
    view.handling
      .filter((entry): entry is typeof entry & { sessionRef: SessionRef } => entry.sessionRef !== null)
      .map((entry) => [entry.sessionRef, entry]),
  );
  const viewRowByRef = new Map(view.sessions.map((row) => [row.sessionRef, row]));

  const items: UnifiedSessionItem[] = snapshot.sessions.map((session: FleetSession) => {
    const viewRow = viewRowByRef.get(session.sessionRef);
    const handling = handlingByRef.get(session.sessionRef);
    const hasDecision = decisionSet.has(session.sessionRef);
    const age = shortAge(session.stateSinceMs, nowMs);
    const pathTail = shortPathTail(session.cwd);

    if (hasDecision || (session.health?.type === "failed" && isDemandLive(session, nowMs)) || viewRow?.waiting) {
      const failed = session.health?.type === "failed" || viewRow?.glyph === "failed";
      return {
        sessionRef: session.sessionRef,
        title: session.title,
        hostLabel: session.hostLabel,
        detail: rowDetail(session.hostLabel, pathTail, age),
        statusLabel: failed ? ROW_STATUS.failed : ROW_STATUS.waiting,
        glyph: failed ? "failed" : "needs",
        bucket: "waiting",
        retrying: false,
        age,
      };
    }

    if (handling) {
      return {
        sessionRef: session.sessionRef,
        title: session.title,
        hostLabel: session.hostLabel,
        detail: handling.summary,
        statusLabel: ROW_STATUS.retrying,
        glyph: "working",
        bucket: "running",
        retrying: true,
        age,
      };
    }

    const group = groupOf({ attention: session.attention, state: session.state });
    if (group === "working") {
      return {
        sessionRef: session.sessionRef,
        title: session.title,
        hostLabel: session.hostLabel,
        detail: rowDetail(session.hostLabel, pathTail, age),
        statusLabel: null,
        glyph: "working",
        bucket: "running",
        retrying: false,
        age,
      };
    }

    const isUnknown = session.state === "unknown";
    const glyph: GlyphState = group === "unread" ? "done" : "idle";
    return {
      sessionRef: session.sessionRef,
      title: session.title,
      hostLabel: session.hostLabel,
      detail: isUnknown
        ? `${session.hostLabel} · ${ROW_STATUS.unknown}`
        : rowDetail(session.hostLabel, pathTail, age),
      statusLabel: null,
      glyph,
      bucket: "finished",
      retrying: false,
      age,
    };
  });

  const bucketRank: Record<SessionBucket, number> = { waiting: 0, running: 1, finished: 2 };
  // Most recent state change first within a bucket, so the session that just changed is on top.
  const changedAtMs = new Map(
    snapshot.sessions.map((session) => [session.sessionRef, session.stateSinceMs ?? session.updatedAtMs] as const),
  );
  return items.sort(
    (a, b) =>
      bucketRank[a.bucket] - bucketRank[b.bucket] ||
      Number(b.retrying) - Number(a.retrying) ||
      (changedAtMs.get(b.sessionRef) ?? 0) - (changedAtMs.get(a.sessionRef) ?? 0) ||
      a.title.localeCompare(b.title),
  );
}
