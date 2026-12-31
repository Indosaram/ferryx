import { useCallback, useEffect, useRef, useState } from "react";
import { AlertTriangle, Check, Copy, Eye, EyeOff, Plug, RefreshCw, RotateCcw, Trash2 } from "lucide-react";

import { copyTextToClipboard } from "../../lib/clipboard";
import { MCP_UI_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";
import {
  clearMcpAudit,
  getMcpClientSnippets,
  getMcpStatus,
  listMcpAudit,
  rotateMcpToken,
  setMcpEnabled,
  type McpAuditEntry,
  type McpAuditOutcome,
  type McpClientSnippets,
  type McpStatus,
} from "../../lib/tauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Alert, AlertDescription } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Card } from "../ui/card";
import { ErrorNote } from "../ui/ErrorNote";
import { SegmentedControl } from "../ui/SegmentedControl";
import { Switch } from "../ui/switch";
import { MicroButton, SettingRow, SettingsGroup, SettingsHeading } from "./primitives";

type SnippetClient = "claude" | "codex" | "cursor";

const SNIPPET_TAB_OPTIONS: readonly { value: SnippetClient; label: string }[] = [
  { value: "claude", label: "Claude Code" },
  { value: "codex", label: "Codex" },
  { value: "cursor", label: "Cursor" },
];

const AUDIT_LIMIT = 50;

function readStoredSnippetTab(): SnippetClient {
  try {
    if (typeof window === "undefined" || !window.localStorage) return "claude";
    const raw = window.localStorage.getItem(MCP_UI_SETTINGS_STORAGE_KEY);
    if (!raw) return "claude";
    const parsed = JSON.parse(raw) as { snippetTab?: unknown };
    if (parsed.snippetTab === "claude" || parsed.snippetTab === "codex" || parsed.snippetTab === "cursor") {
      return parsed.snippetTab;
    }
  } catch {
    // ignore corrupt or unavailable storage
  }
  return "claude";
}

function writeStoredSnippetTab(tab: SnippetClient): void {
  try {
    if (typeof window === "undefined" || !window.localStorage) return;
    window.localStorage.setItem(MCP_UI_SETTINGS_STORAGE_KEY, JSON.stringify({ snippetTab: tab }));
  } catch {
    // ignore quota or unavailable storage
  }
}

function formatAuditTime(timestampMs: number): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) return "—";
  try {
    return new Date(timestampMs).toLocaleTimeString("en-US", {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  } catch {
    return "—";
  }
}

function formatRedactedArgs(value: unknown): string {
  if (value === null || value === undefined) return "{}";
  try {
    const serialized = JSON.stringify(value);
    return serialized.length > 180 ? `${serialized.slice(0, 177)}...` : serialized;
  } catch {
    return String(value);
  }
}

function outcomeBadgeClass(outcome: McpAuditOutcome): string {
  if (outcome === "success") return "border-status-success/40 bg-status-success/10 text-status-success";
  if (outcome === "rejected") return "border-status-warning/40 bg-status-warning/10 text-status-warning";
  return "border-destructive/40 bg-destructive/10 text-destructive";
}

function outcomeLabel(outcome: McpAuditOutcome): string {
  if (outcome === "success") return "Success";
  if (outcome === "rejected") return "Rejected";
  return "Error";
}

export function McpSection() {
  const [status, setStatus] = useState<McpStatus | null>(null);
  const [snippets, setSnippets] = useState<McpClientSnippets | null>(null);
  const [audit, setAudit] = useState<McpAuditEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [toggling, setToggling] = useState(false);
  const [rotating, setRotating] = useState(false);
  const [confirmRotate, setConfirmRotate] = useState(false);
  const [revealedToken, setRevealedToken] = useState<string | null>(null);
  const [refreshingAudit, setRefreshingAudit] = useState(false);
  const [clearingAudit, setClearingAudit] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [warning, setWarning] = useState<string | null>(null);
  const [copyFeedback, setCopyFeedback] = useState<{ target: "token" | "snippet"; ok: boolean; message: string } | null>(null);
  const [snippetTab, setSnippetTab] = useState<SnippetClient>(() => readStoredSnippetTab());
  const [showSnippetToken, setShowSnippetToken] = useState(false);
  const mountedRef = useRef(true);
  const requestIdRef = useRef(0);
  const rotateButtonRef = useRef<HTMLButtonElement | null>(null);
  const cancelRotateButtonRef = useRef<HTMLButtonElement | null>(null);
  const restoreRotateFocusRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (confirmRotate) {
      cancelRotateButtonRef.current?.focus();
    } else if (restoreRotateFocusRef.current) {
      restoreRotateFocusRef.current = false;
      rotateButtonRef.current?.focus();
    }
  }, [confirmRotate]);

  const loadAll = useCallback(async () => {
    const requestId = ++requestIdRef.current;
    setLoading(true);
    setError(null);
    setWarning(null);
    try {
      const [nextStatus, nextSnippets, nextAudit] = await Promise.all([
        getMcpStatus(),
        getMcpClientSnippets(),
        listMcpAudit(AUDIT_LIMIT),
      ]);
      if (!mountedRef.current || requestIdRef.current !== requestId) return;
      setStatus(nextStatus);
      setSnippets(nextSnippets);
      setAudit(nextAudit);
    } catch (err: unknown) {
      if (!mountedRef.current || requestIdRef.current !== requestId) return;
      setError(
        plainError(err, tr("Couldn't load MCP server status.", "MCP 서버 상태를 불러오지 못했습니다.")),
      );
    } finally {
      if (mountedRef.current && requestIdRef.current === requestId) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void loadAll();
  }, [loadAll]);

  useEffect(() => {
    if (!copyFeedback) return;
    const timer = window.setTimeout(() => setCopyFeedback(null), 3000);
    return () => window.clearTimeout(timer);
  }, [copyFeedback]);

  const handleToggleEnabled = async (nextEnabled: boolean) => {
    requestIdRef.current += 1;
    setToggling(true);
    setError(null);
    setWarning(null);
    try {
      const updated = await setMcpEnabled(nextEnabled);
      if (mountedRef.current) setStatus(updated);
    } catch (err: unknown) {
      if (mountedRef.current) {
        setError(
          plainError(
            err,
            nextEnabled
              ? tr("Couldn't turn on the MCP server.", "MCP 서버를 켜지 못했습니다.")
              : tr("Couldn't turn off the MCP server.", "MCP 서버를 끄지 못했습니다."),
          ),
        );
        setToggling(false);
      }
      return;
    }
    try {
      const nextSnippets = await getMcpClientSnippets();
      if (mountedRef.current) setSnippets(nextSnippets);
    } catch {
      if (mountedRef.current) {
        setWarning(
          tr(
            "MCP server updated, but failed to refresh client snippets.",
            "MCP 서버는 업데이트되었지만 클라이언트 스니펫을 새로 고치지 못했습니다.",
          ),
        );
      }
    } finally {
      if (mountedRef.current) setToggling(false);
    }
  };

  const handleRotateToken = async () => {
    requestIdRef.current += 1;
    setRotating(true);
    setError(null);
    setWarning(null);
    restoreRotateFocusRef.current = false;
    setConfirmRotate(false);
    try {
      const rotated = await rotateMcpToken();
      if (mountedRef.current) setRevealedToken(rotated.token);
    } catch (err: unknown) {
      if (mountedRef.current) {
        setError(
          plainError(err, tr("Couldn't rotate the MCP token.", "MCP 토큰을 재발급하지 못했습니다.")),
        );
        setRotating(false);
      }
      return;
    }
    try {
      const [nextStatus, nextSnippets] = await Promise.all([
        getMcpStatus(),
        getMcpClientSnippets(),
      ]);
      if (mountedRef.current) {
        setStatus(nextStatus);
        setSnippets(nextSnippets);
      }
    } catch {
      if (mountedRef.current) {
        setWarning(
          tr(
            "MCP token rotated, but failed to refresh server status or client snippets.",
            "MCP 토큰은 재발급되었지만 서버 상태나 클라이언트 스니펫을 새로 고치지 못했습니다.",
          ),
        );
      }
    } finally {
      if (mountedRef.current) setRotating(false);
    }
  };

  const handleRefreshAudit = async () => {
    setRefreshingAudit(true);
    setError(null);
    setWarning(null);
    try {
      const nextAudit = await listMcpAudit(AUDIT_LIMIT);
      if (mountedRef.current) setAudit(nextAudit);
    } catch (err: unknown) {
      if (mountedRef.current) {
        setError(
          plainError(err, tr("Couldn't refresh the MCP audit log.", "MCP 감사 로그를 새로 고치지 못했습니다.")),
        );
      }
    } finally {
      if (mountedRef.current) setRefreshingAudit(false);
    }
  };

  const handleClearAudit = async () => {
    setClearingAudit(true);
    setError(null);
    setWarning(null);
    try {
      await clearMcpAudit();
      if (mountedRef.current) setAudit([]);
    } catch (err: unknown) {
      if (mountedRef.current) {
        setError(
          plainError(err, tr("Couldn't clear the MCP audit log.", "MCP 감사 로그를 지우지 못했습니다.")),
        );
      }
    } finally {
      if (mountedRef.current) setClearingAudit(false);
    }
  };

  const handleSelectSnippetTab = (nextTab: SnippetClient) => {
    setSnippetTab(nextTab);
    writeStoredSnippetTab(nextTab);
  };

  const handleCopy = async (target: "token" | "snippet", text: string) => {
    const ok = await copyTextToClipboard(text);
    setCopyFeedback(
      ok
        ? {
            target,
            ok: true,
            message:
              target === "token"
                ? tr("Token copied.", "토큰을 복사했습니다.")
                : tr("Snippet copied.", "스니펫을 복사했습니다."),
          }
        : {
            target,
            ok: false,
            message: tr("Could not copy to clipboard.", "클립보드에 복사하지 못했습니다."),
          },
    );
  };

  const activeSnippet = snippets
    ? snippetTab === "claude"
      ? snippets.claudeCode
      : snippetTab === "codex"
        ? snippets.codex
        : snippets.cursor
    : "";
  // The `<...>` placeholder a server without a token yields is not a secret.
  const maskedSnippet = activeSnippet.replace(/(Bearer )[^"\s<]+/g, "$1••••••••");
  const snippetHasToken = maskedSnippet !== activeSnippet;

  const isRunning = Boolean(status?.running);
  const endpointUrl = status?.endpointUrl ?? snippets?.endpointUrl ?? `http://127.0.0.1:${status?.port ?? 3847}/mcp`;
  const effectiveError: PlainError | null =
    error ??
    (status?.lastError
      ? plainError(status.lastError, tr("The MCP server hit an error.", "MCP 서버에 오류가 발생했습니다."))
      : null);

  return (
    <section aria-label="MCP Server">
      <SettingsHeading
        icon={<Plug />}
        title="MCP Server"
        description="Expose Ferryx workspaces, worktrees, terminals, browser tabs, and notifications to local coding agents over loopback Streamable HTTP."
      />

      <Alert role="note" className="mb-6 border-status-warning/40 bg-card text-foreground">
        <AlertTriangle className="size-4 text-status-warning" />
        <AlertDescription className="text-[13px] leading-5 text-muted-foreground">
          Full-access local bridge: enabling MCP lets any authenticated client on loopback (127.0.0.1) create or delete worktrees, spawn and write to terminals, automate browser tabs, and send notifications. It stays off by default.
        </AlertDescription>
      </Alert>

      {effectiveError ? (
        <ErrorNote
          error={effectiveError}
          className="mb-6 rounded-lg border border-destructive/50 bg-card px-4 py-3 text-[13px]"
        />
      ) : null}

      {warning ? (
        <Alert role="alert" className="mb-6 border-status-warning/40 bg-card text-foreground">
          <AlertTriangle className="size-4 text-status-warning" />
          <AlertDescription className="text-[13px] text-status-warning">{warning}</AlertDescription>
        </Alert>
      ) : null}

      <SettingsGroup title="Server">
        <SettingRow
          label="Enable built-in MCP server"
          description="Listens on 127.0.0.1 with Bearer token authentication. Also available via the ferryx mcp stdio bridge."
        >
          <div className="flex items-center gap-3">
            <Badge
              role="status"
              variant="outline"
              className={
                isRunning
                  ? "border-status-success/40 bg-status-success/10 text-[12px] font-medium text-status-success"
                  : "border-border bg-card text-[12px] font-medium text-muted-foreground"
              }
            >
              {isRunning ? "Running" : "Off"}
            </Badge>
            <Switch
              aria-label="Enable built-in MCP server"
              checked={Boolean(status?.enabled)}
              disabled={loading || toggling}
              onCheckedChange={(checked) => {
                void handleToggleEnabled(checked);
              }}
            />
          </div>
        </SettingRow>

        <SettingRow
          label="Loopback endpoint"
          description="Bound strictly to 127.0.0.1; never exposed on LAN or public interfaces."
        >
          <code className="selectable rounded-md border border-border bg-background px-2.5 py-1 font-mono text-[13px] text-foreground">
            {endpointUrl}
          </code>
        </SettingRow>

        <div className="border-t border-border/50 px-4 py-3.5">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="min-w-0">
              <div className="text-[14px] font-medium text-foreground">Bearer token</div>
              <div className="mt-0.5 text-[13px] text-muted-foreground">
                {revealedToken
                  ? "Shown once after rotation. Copy it now before leaving this view."
                  : status?.hasToken
                    ? "Stored on disk (0600) and masked in this view."
                    : "Generated automatically when you enable the server."}
              </div>
            </div>
            <div className="flex items-center gap-2">
              {confirmRotate ? (
                <>
                  <MicroButton
                    ref={cancelRotateButtonRef}
                    variant="outline"
                    disabled={rotating}
                    onClick={() => {
                      restoreRotateFocusRef.current = true;
                      setConfirmRotate(false);
                    }}
                  >
                    Cancel
                  </MicroButton>
                  <MicroButton
                    variant="destructive"
                    disabled={rotating}
                    onClick={() => {
                      void handleRotateToken();
                    }}
                  >
                    <RotateCcw className="mr-1.5 size-3.5" />
                    Confirm rotate
                  </MicroButton>
                </>
              ) : (
                <MicroButton
                  ref={rotateButtonRef}
                  variant="outline"
                  disabled={loading || rotating}
                  onClick={() => setConfirmRotate(true)}
                >
                  <RotateCcw className="mr-1.5 size-3.5" />
                  Rotate token
                </MicroButton>
              )}
            </div>
          </div>

          <div className="mt-3 flex items-center gap-2">
            <code
              data-testid="mcp-token-value"
              className="selectable min-w-0 flex-1 overflow-x-auto whitespace-nowrap rounded-md border border-border bg-background px-2.5 py-1.5 font-mono text-[13px] text-foreground"
            >
              {revealedToken ?? (status?.hasToken ? status.tokenMasked : "Not generated yet")}
            </code>
            {revealedToken ? (
              <MicroButton
                variant="outline"
                onClick={() => {
                  void handleCopy("token", revealedToken);
                }}
              >
                {copyFeedback?.target === "token" && copyFeedback.ok ? (
                  <Check className="mr-1.5 size-3.5 text-status-success" />
                ) : (
                  <Copy className="mr-1.5 size-3.5" />
                )}
                Copy token
              </MicroButton>
            ) : null}
          </div>
          {copyFeedback?.target === "token" ? (
            <p
              role={copyFeedback.ok ? "status" : "alert"}
              className={`mt-1.5 text-[13px] ${copyFeedback.ok ? "text-status-success" : "text-destructive"}`}
            >
              {copyFeedback.message}
            </p>
          ) : null}
        </div>
      </SettingsGroup>

      <SettingsGroup
        title="Client Setup Snippets"
        description="Paste the configuration below into your MCP client."
        action={
          <>
            {snippetHasToken ? (
              <MicroButton variant="outline" onClick={() => setShowSnippetToken((shown) => !shown)}>
                {showSnippetToken ? <EyeOff className="mr-1.5 size-3.5" /> : <Eye className="mr-1.5 size-3.5" />}
                {showSnippetToken ? "Hide token" : "Show token"}
              </MicroButton>
            ) : null}
            <MicroButton
              variant="outline"
              disabled={!activeSnippet}
              onClick={() => {
                void handleCopy("snippet", activeSnippet);
              }}
            >
              {copyFeedback?.target === "snippet" && copyFeedback.ok ? (
                <Check className="mr-1.5 size-3.5 text-status-success" />
              ) : (
                <Copy className="mr-1.5 size-3.5" />
              )}
              Copy snippet
            </MicroButton>
          </>
        }
        bare
      >
        <Card className="rounded-[10px] border border-border bg-card p-4 shadow-none">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <SegmentedControl
              label="MCP client snippet format"
              options={SNIPPET_TAB_OPTIONS}
              value={snippetTab}
              onChange={(value) => handleSelectSnippetTab(value as SnippetClient)}
            />
            {copyFeedback?.target === "snippet" ? (
              <span
                role={copyFeedback.ok ? "status" : "alert"}
                className={`text-[13px] ${copyFeedback.ok ? "text-status-success" : "text-destructive"}`}
              >
                {copyFeedback.message}
              </span>
            ) : null}
          </div>
          <pre
            data-testid="mcp-snippet-code"
            className="selectable overflow-x-auto rounded-md border border-border bg-background p-3 font-mono text-[13px] leading-5 text-foreground"
          >
            {(showSnippetToken ? activeSnippet : maskedSnippet) || "Enable the MCP server in the desktop app to generate a client snippet."}
          </pre>
        </Card>
      </SettingsGroup>

      <SettingsGroup
        title="Audit Log"
        description="Recent MCP tool calls with secret-like argument keys redacted."
        action={
          <>
            <MicroButton
              variant="outline"
              disabled={refreshingAudit || loading}
              onClick={() => {
                void handleRefreshAudit();
              }}
            >
              <RefreshCw className="mr-1.5 size-3.5" />
              Refresh
            </MicroButton>
            <MicroButton
              variant="outline"
              disabled={clearingAudit || audit.length === 0}
              onClick={() => {
                void handleClearAudit();
              }}
            >
              <Trash2 className="mr-1.5 size-3.5" />
              Clear
            </MicroButton>
          </>
        }
        bare
      >
        <Card className="rounded-[10px] border border-border bg-card p-0 shadow-none">
          {audit.length === 0 ? (
            <div className="px-4 py-6 text-center text-[13px] text-muted-foreground">
              No MCP tool calls recorded yet.
            </div>
          ) : (
            <ul className="divide-y divide-border/50" aria-label="Recent MCP tool calls">
              {audit.map((entry) => (
                <li key={entry.id} className="px-4 py-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex min-w-0 items-center gap-2">
                      <code className="font-mono text-[13px] font-medium text-foreground">
                        {entry.toolName}
                      </code>
                      <Badge
                        variant="outline"
                        className={`text-[12px] font-medium ${outcomeBadgeClass(entry.outcome)}`}
                      >
                        {outcomeLabel(entry.outcome)}
                      </Badge>
                      {entry.errorCode ? (
                        <span className="font-mono text-[12px] text-destructive">
                          {entry.errorCode}
                        </span>
                      ) : null}
                    </div>
                    <div className="flex items-center gap-2 text-[12px] text-muted-foreground">
                      <span>{entry.clientName}</span>
                      <span>{entry.durationMs}ms</span>
                      <span>{formatAuditTime(entry.timestampMs)}</span>
                    </div>
                  </div>
                  <div
                    className="mt-1 truncate font-mono text-[12px] text-muted-foreground"
                    title={JSON.stringify(entry.argumentsRedacted, null, 2)}
                  >
                    {formatRedactedArgs(entry.argumentsRedacted)}
                  </div>
                </li>
              ))}
            </ul>
          )}
        </Card>
      </SettingsGroup>
    </section>
  );
}
