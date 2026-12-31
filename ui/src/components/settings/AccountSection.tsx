import { useEffect, useRef, useState } from "react";
import { ArrowRight, LogOut, User } from "lucide-react";

import { adoptAccountSession, adoptAccountSessionWithReport } from "../../lib/accountPairing";
import { getAccountEnrollmentStatus, type AccountEnrollmentStatus } from "../../lib/tauri";
import {
  ACCOUNT_SESSION_CHANGED_EVENT,
  clearAccountSessionExpired,
  clearStoredAccountSessionToken,
  getAccountSessionExpiredOrigin,
  getConfiguredAccountOrigin,
  getStoredAccountSessionToken,
  getStoredAccountTokenOrigin,
  logoutAccountSession,
  markAccountSessionExpired,
  normalizeAccountOrigin,
  storeAccountOrigin,
} from "../../remote/accountSession";
import { tr } from "../../mail/app/i18n/language";
import { revokeDrafts } from "../../remote/chat/composer/draftStorage";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Switch } from "../ui/switch";
import { AccountSignIn } from "./AccountSignIn";
import { MicroButton, SettingField, SettingRow, SettingsGroup, SettingsHeading } from "./primitives";

/** Stop-only setting: "off" disables automatic account pairing. Absent means on. */
export const AUTO_PAIR_KEY = "ferryx.remote.autoPairAccountMachines";

export function readAutoPairEnabled(): boolean {
  if (typeof window === "undefined" || !window.localStorage) return true;
  return window.localStorage.getItem(AUTO_PAIR_KEY) !== "off";
}

export function writeAutoPairEnabled(enabled: boolean): void {
  if (typeof window === "undefined" || !window.localStorage) return;
  if (enabled) window.localStorage.removeItem(AUTO_PAIR_KEY);
  else window.localStorage.setItem(AUTO_PAIR_KEY, "off");
}

export function validateAccountOrigin(raw: string): { origin: string } | { error: string } {
  let next: URL;
  try {
    next = new URL(raw.trim());
  } catch {
    return { error: tr("Enter an HTTPS account server URL.", "HTTPS 계정 서버 주소를 입력해 주세요.") };
  }
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(next.hostname);
  if (
    (next.protocol !== "https:" && !(next.protocol === "http:" && loopback)) ||
    next.username ||
    next.password ||
    next.pathname !== "/" ||
    next.search ||
    next.hash
  ) {
    return {
      error: tr(
        "Use an HTTPS server URL without a path, username, or password (HTTP is allowed only on this machine).",
        "경로, 사용자 이름, 비밀번호가 없는 HTTPS 서버 주소를 입력해 주세요(HTTP는 이 컴퓨터에서만 허용됩니다).",
      ),
    };
  }
  return { origin: next.origin };
}

export function formatOriginHost(origin: string): string {
  try {
    return new URL(origin).host;
  } catch {
    return origin;
  }
}

export interface AccountSectionProps {
  accountOrigin?: string;
  accountOriginResolver?: () => string;
  accountSessionToken?: string | null;
  onAccountSessionChange?: (token: string | null, origin: string) => void;
  onOpenPlan?: () => void;
  onOpenRemote?: () => void;
}

export function AccountSection({
  accountOrigin: accountOriginProp,
  accountOriginResolver = getConfiguredAccountOrigin,
  accountSessionToken: accountSessionTokenProp,
  onAccountSessionChange,
  onOpenPlan,
  onOpenRemote,
}: AccountSectionProps) {
  const [configuredOrigin, setConfiguredOrigin] = useState(() => accountOriginResolver());
  const accountOrigin = accountOriginProp ?? configuredOrigin;
  const [accountOriginDraft, setAccountOriginDraft] = useState(accountOrigin);
  const [accountOriginError, setAccountOriginError] = useState<string | null>(null);
  const [accountToken, setAccountToken] = useState<string | null>(() => {
    if (accountSessionTokenProp !== undefined) return accountSessionTokenProp;
    return getStoredAccountSessionToken(accountOrigin);
  });
  const [signedInEmail, setSignedInEmail] = useState<string>("");
  const [enrollment, setEnrollment] = useState<AccountEnrollmentStatus | null>(null);
  const [autoPair, setAutoPairState] = useState<boolean>(readAutoPairEnabled);
  const [expiredOrigin, setExpiredOrigin] = useState<string | null>(() => getAccountSessionExpiredOrigin());

  useEffect(() => {
    if (accountSessionTokenProp !== undefined) {
      setAccountToken(accountSessionTokenProp);
    }
  }, [accountSessionTokenProp]);

  useEffect(() => {
    setAccountOriginDraft(accountOrigin);
  }, [accountOrigin]);

  useEffect(() => {
    if (accountSessionTokenProp !== undefined) return;
    const sync = () => {
      const nextOrigin = accountOriginProp ?? accountOriginResolver();
      setConfiguredOrigin(nextOrigin);
      setAccountToken(getStoredAccountSessionToken(nextOrigin));
    };
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, sync);
    window.addEventListener("storage", sync);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, sync);
      window.removeEventListener("storage", sync);
    };
  }, [accountOriginProp, accountOriginResolver, accountSessionTokenProp]);

  const onAccountSessionChangeRef = useRef(onAccountSessionChange);
  onAccountSessionChangeRef.current = onAccountSessionChange;

  useEffect(() => {
    onAccountSessionChangeRef.current?.(accountToken, accountOrigin);
  }, [accountToken, accountOrigin]);

  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key === AUTO_PAIR_KEY) setAutoPairState(readAutoPairEnabled());
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);

  useEffect(() => {
    const syncExpired = () => {
      setExpiredOrigin(getAccountSessionExpiredOrigin());
    };
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncExpired);
    window.addEventListener("storage", syncExpired);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncExpired);
      window.removeEventListener("storage", syncExpired);
    };
  }, []);

  useEffect(() => {
    if (!accountToken || !autoPair) return;
    let active = true;
    void adoptAccountSessionWithReport(accountOrigin, accountToken).then((report) => {
      if (!active) return;
      if (report?.blocked === "UNAUTHORIZED" || report?.blocked === "SESSION_EXPIRED") {
        markAccountSessionExpired(accountOrigin);
        setExpiredOrigin(normalizeAccountOrigin(accountOrigin));
        endAccountSession(accountOrigin, { preserveExpiredNotice: true });
      }
    });
    return () => {
      active = false;
    };
  }, [accountToken, accountOrigin, autoPair]);

  useEffect(() => {
    if (!accountToken) {
      setEnrollment(null);
      return;
    }
    let active = true;
    getAccountEnrollmentStatus()
      .then((status) => {
        if (active) setEnrollment(typeof status?.enrolled === "boolean" ? status : null);
      })
      .catch(() => {
        if (active) setEnrollment(null);
      });
    return () => {
      active = false;
    };
  }, [accountToken]);

  const endAccountSession = (
    originForDaemon: string = accountOrigin,
    options?: { forgetAccountHosts?: boolean; preserveExpiredNotice?: boolean },
  ) => {
    if (!options?.preserveExpiredNotice) {
      clearAccountSessionExpired();
      setExpiredOrigin(null);
    }
    clearStoredAccountSessionToken();
    setAccountToken(null);
    setSignedInEmail("");
    setEnrollment(null);
    void adoptAccountSession(
      originForDaemon,
      null,
      options?.forgetAccountHosts ? { forgetAccountHosts: true } : undefined,
    );
  };

  const handleSignOut = () => {
    if (accountToken) {
      const issuerOrigin = getStoredAccountTokenOrigin() || accountOrigin;
      void logoutAccountSession(issuerOrigin, accountToken);
    }
    endAccountSession(accountOrigin, { forgetAccountHosts: true });
    // The next account must not find what this one was writing.
    revokeDrafts(window.localStorage);
  };

  const handleAutoPairChange = (enabled: boolean) => {
    writeAutoPairEnabled(enabled);
    setAutoPairState(enabled);
  };

  const handleUseAccountOrigin = () => {
    const result = validateAccountOrigin(accountOriginDraft);
    if ("error" in result) {
      setAccountOriginError(result.error);
      return;
    }
    setAccountOriginError(null);
    if (result.origin === accountOrigin) return;
    storeAccountOrigin(result.origin);
    handleSignOut();
    setConfiguredOrigin(result.origin);
    setAccountOriginDraft(result.origin);
  };

  const host = formatOriginHost(accountOrigin);
  const normalizedAccountOrigin = normalizeAccountOrigin(accountOrigin);
  const sessionExpired = !accountToken && expiredOrigin !== null && expiredOrigin === normalizedAccountOrigin;

  return (
    <section aria-labelledby="settings-account-heading">
      <SettingsHeading
        icon={<User />}
        title="Account"
        description="Sign in to sync machines across your devices, reach them from your phone, and manage your plan."
      />
      <h2 id="settings-account-heading" className="sr-only">
        Account
      </h2>

      {!accountToken ? (
        <SettingsGroup title="Sign in" bare>
          {sessionExpired ? (
            <div
              role="alert"
              data-testid="account-session-expired-notice"
              className="mb-3 rounded-[10px] border border-status-warning-border bg-status-warning-container px-4 py-2.5 text-[12px] text-status-warning-on"
            >
              {tr(
                "Your account session expired. Sign in again to sync new machines across your devices.",
                "계정 세션이 만료되었습니다. 기기 간에 새 컴퓨터를 동기화하려면 다시 로그인하세요.",
              )}
            </div>
          ) : null}
          <AccountSignIn
            key={accountOrigin}
            origin={accountOrigin}
            onSignIn={(tok, email) => {
              if (getConfiguredAccountOrigin() === accountOrigin || accountOriginProp === accountOrigin) {
                clearAccountSessionExpired();
                setExpiredOrigin(null);
                setAccountToken(tok);
                setSignedInEmail(email ?? "");
              }
            }}
          />
        </SettingsGroup>
      ) : (
        <>
          <SettingsGroup title="Signed-in account">
            <div
              data-testid="account-status-bar"
              className="flex flex-wrap items-center justify-between gap-4 border-b border-border/50 px-4 py-3.5 last:border-b-0"
            >
              <div className="min-w-0 space-y-0.5">
                <div className="flex flex-wrap items-center gap-2 text-[13px] font-medium text-foreground">
                  <span>{signedInEmail || "Ferryx Account"}</span>
                  <Badge
                    variant="outline"
                    className="h-5 border-status-success-border/40 bg-status-success-container px-1.5 py-0 text-[12px] font-medium text-status-success-on"
                  >
                    Account Active
                  </Badge>
                </div>
                <p className="truncate text-[12px] text-muted-foreground">
                  Server: <span className="font-mono">{host}</span>
                  {enrollment?.enrolled ? " · This computer is enrolled" : ""}
                </p>
              </div>
              <Button type="button" variant="outline" size="sm" onClick={handleSignOut} aria-label="Sign Out">
                <LogOut className="mr-1.5 size-3.5" />
                Sign Out
              </Button>
            </div>

            {onOpenPlan ? (
              <SettingRow
                label="Plan & remote usage"
                description="View your machine limit, billing status, and team seats."
              >
                <MicroButton type="button" variant="outline" onClick={onOpenPlan}>
                  Manage plan
                </MicroButton>
              </SettingRow>
            ) : null}
          </SettingsGroup>

          <SettingsGroup
            title="Machine pairing"
            description="How computers signed in to this account connect to each other."
            action={
              onOpenRemote ? (
                <MicroButton type="button" variant="ghost" onClick={onOpenRemote} className="gap-1 text-muted-foreground hover:text-foreground">
                  Open Remote
                  <ArrowRight className="size-3" />
                </MicroButton>
              ) : null
            }
          >
            <SettingRow
              label="Pair account machines automatically"
              description="When you sign in, this computer and every machine on your account pair with each other automatically. Turn this off to pair machines manually from Remote."
            >
              <Switch
                id="auto-pair-machines"
                aria-label="Pair account machines automatically"
                checked={autoPair}
                onCheckedChange={handleAutoPairChange}
              />
            </SettingRow>
          </SettingsGroup>
        </>
      )}

      {!accountOriginProp ? (
        <SettingsGroup
          title="Account server"
          description="Only change this if you run your own Ferryx account authority."
        >
          <SettingField
            label="Account server URL"
            htmlFor="account-server-url"
            description="Sign in and enroll machines through this server. Switching signs you out of the current session and does not change the relay tunnel on this machine."
          >
            <div className="flex flex-wrap items-center gap-2">
              <Input
                id="account-server-url"
                type="url"
                value={accountOriginDraft}
                onChange={(e) => setAccountOriginDraft(e.target.value)}
                className="h-8 w-full max-w-80 font-mono text-[13px]"
              />
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={accountOriginDraft.trim() === accountOrigin}
                onClick={handleUseAccountOrigin}
              >
                Use account server
              </Button>
            </div>
            {accountOriginError ? <ErrorNote error={accountOriginError} className="mt-2 text-[13px]" /> : null}
          </SettingField>
        </SettingsGroup>
      ) : null}
    </section>
  );
}

export default AccountSection;
