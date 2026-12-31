import { useCallback, useEffect, useState } from "react";
import { Copy, Laptop, RefreshCw, Trash2 } from "lucide-react";

import { extractBrowserErrorCode } from "../../lib/browserTauri";
import { openBrowserUrlInNewTab } from "../../lib/browserExtensions";
import {
  browserSyncErrorText,
  disableBrowserSync,
  enableBrowserSync,
  getBrowserSyncDevices,
  getBrowserSyncRecoverySecret,
  getBrowserSyncStatus,
  getSyncedDeviceTabs,
  onBrowserSyncChanged,
  recoverBrowserSync,
  removeBrowserSyncDevice,
  resetBrowserSyncKey,
  syncBrowserNow,
  type BrowserSyncDevice,
  type BrowserSyncError,
  type BrowserSyncMeta,
  type BrowserSyncStatus,
  type SyncedDeviceTabs,
} from "../../lib/browserSync";
import {
  getRemoveMachineConfirmText,
  REMOVE_MACHINE_CONFIRM_TEXT,
  removeSyncedMachine,
} from "../../lib/vault";
import { copyTextToClipboard } from "../../lib/clipboard";
import { errorDetail, plainError, userFacingError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { SettingRow, SettingsGroup } from "./primitives";

function syncError(failure: unknown, lead: string): PlainError {
  const code = extractBrowserErrorCode(failure);
  if (code === "DAEMON_UPGRADE_REQUIRED") {
    return {
      text: tr(
        "Update the Ferryx background service to remove synced devices.",
        "동기화된 기기를 제거하려면 Ferryx 백그라운드 서비스를 업데이트하세요.",
      ),
      detail: errorDetail(failure),
    };
  }
  const mapped = browserSyncErrorText(code);
  if (mapped !== code) {
    return { text: mapped, detail: errorDetail(failure) };
  }
  return plainError(failure, lead);
}

function syncLastErrorText(lastError: BrowserSyncError): string {
  if (lastError.code === "DAEMON_UPGRADE_REQUIRED") {
    return tr(
      "Update the Ferryx background service to remove synced devices.",
      "동기화된 기기를 제거하려면 Ferryx 백그라운드 서비스를 업데이트하세요.",
    );
  }
  const mapped = browserSyncErrorText(lastError.code);
  if (mapped !== lastError.code) return mapped;
  return userFacingError(lastError, {
    lead: tr("Couldn't sync browser data.", "브라우저 데이터를 동기화하지 못했습니다."),
  });
}

function formatTime(ms: number | null): string {
  return ms ? new Date(ms).toLocaleString("en-US") : "Never";
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

type Confirming = "reset" | "disable" | "secret" | null;

/**
 * Settings > Browser > Sync: turn end-to-end encrypted sync on or off, show the recovery secret,
 * get the key onto this device, list the account's devices and their open tabs.
 */
export function BrowserSyncGroup() {
  const [status, setStatus] = useState<BrowserSyncStatus | null>(null);
  const [meta, setMeta] = useState<BrowserSyncMeta | null>(null);
  const [remoteTabs, setRemoteTabs] = useState<SyncedDeviceTabs[]>([]);
  const [deviceName, setDeviceName] = useState("");
  const [secretInput, setSecretInput] = useState("");
  const [shownSecret, setShownSecret] = useState<string | null>(null);
  const [confirming, setConfirming] = useState<Confirming>(null);
  const [pendingRemoveDevice, setPendingRemoveDevice] = useState<BrowserSyncDevice | null>(null);
  const [removeConfirmText, setRemoveConfirmText] = useState(REMOVE_MACHINE_CONFIRM_TEXT);
  const [removalNotice, setRemovalNotice] = useState<string | null>(null);
  const [deleteServerData, setDeleteServerData] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);

  useEffect(() => {
    let active = true;
    void getRemoveMachineConfirmText()
      .then((text) => {
        if (active && text.trim()) setRemoveConfirmText(text);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    try {
      const next = await getBrowserSyncStatus();
      setStatus(next);
      if (next.enabled) {
        setRemoteTabs(await getSyncedDeviceTabs());
        setMeta(await getBrowserSyncDevices().catch(() => null));
      } else {
        setMeta(null);
        setRemoteTabs([]);
      }
    } catch (failure) {
      setError(syncError(failure, tr("Couldn't load sync status.", "동기화 상태를 불러오지 못했습니다.")));
    }
  }, []);

  useEffect(() => {
    void refresh();
    const unlisten = Promise.resolve()
      .then(() => onBrowserSyncChanged(() => void refresh()))
      .catch(() => null);
    return () => {
      void unlisten.then((dispose) => dispose?.());
    };
  }, [refresh]);

  const run = (operation: () => Promise<void>, lead: string) => {
    setBusy(true);
    setError(null);
    void operation()
      .catch((failure: unknown) => setError(syncError(failure, lead)))
      .finally(() => {
        setBusy(false);
        void refresh();
      });
  };

  if (status === null) {
    return error ? (
      <SettingsGroup title="Sync">
        <ErrorNote error={error} data-testid="sync-error" className="text-[13px]" />
      </SettingsGroup>
    ) : null;
  }

  const enable = () =>
    run(async () => {
      const outcome = await enableBrowserSync(deviceName.trim() || "This device");
      if (outcome.outcome === "created" && outcome.recoverySecret) setShownSecret(outcome.recoverySecret);
    }, tr("Couldn't turn on sync.", "동기화를 켜지 못했습니다."));

  const copySecret = (secret: string) => {
    void copyTextToClipboard(secret).then((copied) => {
      if (!copied) {
        setError(
          tr(
            "The clipboard isn't available. Write the secret down instead.",
            "클립보드를 사용할 수 없습니다. 대신 복구 암호를 직접 적어 두세요.",
          ),
        );
      }
    });
  };

  const description =
    "Profiles, Spaces, folders, shared tabs, bookmarks, history, and browser settings sync end-to-end encrypted: the server stores only ciphertext. Saved passwords and agent secrets sync through the vault's paired-host sync and encrypted account mailbox (Settings > Vault > Devices). Cookies and extensions stay on each device.";

  return (
    <SettingsGroup title="Sync" description={description}>
      {error ? (
        <ErrorNote error={error} data-testid="sync-error" className="mb-3 text-[13px]" />
      ) : null}

      {removalNotice ? (
        <div
          role="status"
          data-testid="sync-removal-notice"
          className="mb-3 rounded-md border border-border bg-panel p-3 text-[13px] text-foreground"
        >
          <p>{removalNotice}</p>
        </div>
      ) : null}

      {shownSecret ? (
        <div data-testid="sync-recovery-secret" className="mb-4 rounded-md border border-border bg-panel p-3">
          <p className="mb-2 text-[13px] text-foreground">
            Recovery secret. Keep it somewhere safe: it is the only way to get your synced data onto a new device
            if no other device can share the key. Ferryx can't recover it for you.
          </p>
          <code className="block break-all font-mono text-[14px]">{shownSecret}</code>
          <div className="mt-2 flex gap-2">
            <Button size="sm" variant="outline" onClick={() => copySecret(shownSecret)}>
              <Copy className="mr-1 size-3.5" /> Copy
            </Button>
            <Button size="sm" data-testid="sync-secret-done" onClick={() => setShownSecret(null)}>
              I saved it
            </Button>
          </div>
        </div>
      ) : null}

      {!status.signedIn ? (
        <p data-testid="sync-signed-out" className="text-[13px] text-muted-foreground">
          Sign in to your Ferryx account (Settings &gt; Account) to sync this browser across your devices.
        </p>
      ) : status.state === "accountMismatch" ? (
        <div data-testid="sync-account-mismatch" className="mb-4 rounded-md border border-border p-3">
          <p className="mb-2 text-[13px] text-muted-foreground">
            {browserSyncErrorText("SYNC_ACCOUNT_CHANGED")}
          </p>
          <div className="flex flex-wrap gap-2">
            <Button
              size="sm"
              data-testid="sync-adopt-account"
              disabled={busy}
              onClick={() =>
                run(async () => {
                  const outcome = await enableBrowserSync(
                    deviceName.trim() || status.deviceName || "This device",
                    true,
                  );
                  if (outcome.outcome === "created" && outcome.recoverySecret) {
                    setShownSecret(outcome.recoverySecret);
                  }
                }, tr("Couldn't switch sync to this account.", "이 계정으로 동기화를 전환하지 못했습니다."))
              }
            >
              Switch sync to this account
            </Button>
            <Button
              size="sm"
              variant="outline"
              data-testid="sync-disconnect-account"
              disabled={busy}
              onClick={() =>
                run(
                  () => disableBrowserSync(false),
                  tr("Couldn't turn off sync.", "동기화를 끄지 못했습니다."),
                )
              }
            >
              Turn off sync for previous account
            </Button>
          </div>
        </div>
      ) : !status.enabled && status.state === "needsKey" ? (
        <div data-testid="sync-needs-key" className="mb-4 rounded-md border border-border p-3">
          <p className="mb-2 text-[13px] text-muted-foreground">
            This device needs the sync key. Approve it from a device that already syncs (Passwords &gt; Devices),
            and the key arrives on its next sync. Or enter the recovery secret.
          </p>
          <div className="flex gap-2">
            <Input
              data-testid="sync-secret-input"
              placeholder="FXS1-..."
              value={secretInput}
              onChange={(event) => setSecretInput(event.target.value)}
              className="flex-1 font-mono"
            />
            <Button
              data-testid="sync-recover"
              disabled={busy || !secretInput.trim()}
              onClick={() =>
                run(async () => {
                  await recoverBrowserSync(secretInput);
                  setSecretInput("");
                }, tr("Couldn't unlock sync with that recovery secret.", "복구 암호로 동기화를 잠금 해제하지 못했습니다."))
              }
            >
              Use secret
            </Button>
          </div>
        </div>
      ) : !status.enabled ? (
        <SettingRow title="Turn on sync" description="Name this device so you can tell it apart in the device list.">
          <div className="flex gap-2">
            <Input
              data-testid="sync-device-name"
              placeholder="This device"
              value={deviceName}
              onChange={(event) => setDeviceName(event.target.value)}
              className="w-48"
            />
            <Button data-testid="sync-enable" disabled={busy} onClick={enable}>
              Turn on
            </Button>
          </div>
        </SettingRow>
      ) : (
        <>
          {status.state === "pausedOldApp" || status.pausedByOldApp ? (
            <div
              role="status"
              data-testid="sync-paused-old-app"
              className="mb-4 rounded-md border border-border bg-panel p-3 text-[13px] text-foreground"
            >
              <p>{browserSyncErrorText("BROWSER_SYNC_PAUSED_OLD_APP")}</p>
            </div>
          ) : null}

          <SettingRow
            title={
              status.state === "pausedOldApp" || status.pausedByOldApp
                ? `Sync paused for ${status.deviceName || "this device"}`
                : `Syncing as ${status.deviceName || "this device"}`
            }
            description={
              status.state === "pausedOldApp" || status.pausedByOldApp
                ? browserSyncErrorText("BROWSER_SYNC_PAUSED_OLD_APP")
                : status.lastError
                  ? syncLastErrorText(status.lastError)
                  : `Last synced: ${formatTime(status.lastSyncAt)}`
            }
          >
            <Button
              data-testid="sync-now"
              variant="outline"
              disabled={busy || !status.hasKey || status.state === "pausedOldApp" || Boolean(status.pausedByOldApp)}
              onClick={() =>
                run(
                  async () => void (await syncBrowserNow()),
                  tr("Couldn't sync right now.", "지금 동기화하지 못했습니다."),
                )
              }
            >
              <RefreshCw className="mr-1 size-3.5" /> Sync now
            </Button>
          </SettingRow>

          {!status.hasKey ? (
            <div data-testid="sync-needs-key" className="mb-4 rounded-md border border-border p-3">
              <p className="mb-2 text-[13px] text-muted-foreground">
                This device needs the sync key. Approve it from a device that already syncs (Passwords &gt; Devices),
                and the key arrives on its next sync. Or enter the recovery secret.
              </p>
              <div className="flex gap-2">
                <Input
                  data-testid="sync-secret-input"
                  placeholder="FXS1-..."
                  value={secretInput}
                  onChange={(event) => setSecretInput(event.target.value)}
                  className="flex-1 font-mono"
                />
                <Button
                  data-testid="sync-recover"
                  disabled={busy || !secretInput.trim()}
                  onClick={() =>
                    run(async () => {
                      await recoverBrowserSync(secretInput);
                      setSecretInput("");
                    }, tr("Couldn't unlock sync with that recovery secret.", "복구 암호로 동기화를 잠금 해제하지 못했습니다."))
                  }
                >
                  Use secret
                </Button>
              </div>
            </div>
          ) : null}

          {meta ? (
            <div className="mb-4">
              <div className="mb-2 text-[13px] font-medium text-foreground">Devices</div>
              <ul data-testid="sync-devices" className="space-y-1">
                {meta.devices.map((device) => {
                  const tabs = remoteTabs.find((entry) => entry.deviceId === device.deviceId);
                  const isThis = device.deviceId === status.deviceId;
                  return (
                    <li key={device.deviceId} data-testid="sync-device" className="rounded-md border border-border p-2">
                      <div className="flex items-center gap-2 text-[13px]">
                        <Laptop className="size-3.5 text-muted-foreground" />
                        <span className="font-medium">{device.name}</span>
                        {isThis ? <span className="text-muted-foreground">(this device)</span> : null}
                        <span className="ml-auto text-muted-foreground">Seen {formatTime(device.lastSeenAt * 1000)}</span>
                        {isThis ? null : (
                          <Button
                            size="sm"
                            variant="ghost"
                            aria-label={`Remove ${device.name}`}
                            data-testid="sync-device-remove"
                            disabled={busy}
                            onClick={() => {
                              setError(null);
                              setRemovalNotice(null);
                              setPendingRemoveDevice(device);
                            }}
                          >
                            <Trash2 className="size-3.5" />
                          </Button>
                        )}
                      </div>
                      {pendingRemoveDevice?.deviceId === device.deviceId ? (
                        <div
                          data-testid="sync-device-remove-confirm-panel"
                          className="mt-2 space-y-2 rounded-md border border-destructive/40 bg-destructive/5 p-2.5 text-[12px]"
                        >
                          <p
                            data-testid="sync-device-remove-confirm-text"
                            className="leading-relaxed text-foreground"
                          >
                            {removeConfirmText}
                          </p>
                          <div className="flex flex-wrap items-center justify-end gap-2">
                            <Button
                              size="sm"
                              variant="outline"
                              data-testid="sync-device-remove-cancel"
                              disabled={busy}
                              onClick={() => setPendingRemoveDevice(null)}
                            >
                              Cancel
                            </Button>
                            <Button
                              size="sm"
                              variant="destructive"
                              data-testid="sync-device-remove-confirm"
                              disabled={busy}
                              onClick={() =>
                                run(async () => {
                                  try {
                                    const outcome = await removeSyncedMachine(device.deviceId);
                                    setPendingRemoveDevice(null);
                                    if (outcome.rotationPending) {
                                      setRemovalNotice(
                                        `Removed ${device.name} locally from browser sync and vault. Sync key rotation is still pending and will finish automatically when the account service is reachable; your recovery secret will change once rotation finishes.`,
                                      );
                                    } else if (outcome.recoverySecretChanged) {
                                      setRemovalNotice(
                                        `Removed ${device.name} from browser sync and vault. Your account sync key rotated and your recovery secret changed — view and save the new recovery secret below.`,
                                      );
                                    } else {
                                      setRemovalNotice(`Removed ${device.name} from browser sync and vault.`);
                                    }
                                  } catch (failure: unknown) {
                                    const code = extractBrowserErrorCode(failure);
                                    if (code === "DAEMON_UPGRADE_REQUIRED") {
                                      await removeBrowserSyncDevice(device.deviceId);
                                      setPendingRemoveDevice(null);
                                      setRemovalNotice(`Removed ${device.name} from browser sync.`);
                                      return;
                                    }
                                    throw failure;
                                  }
                                }, tr("Couldn't remove that device.", "해당 기기를 제거하지 못했습니다."))
                              }
                            >
                              Confirm remove
                            </Button>
                          </div>
                        </div>
                      ) : null}
                      {tabs
                        ? tabs.spaces.flatMap((space) =>
                            space.tabs.map((tab, index) => (
                              <button
                                key={`${space.id}-${index}`}
                                type="button"
                                data-testid="sync-remote-tab"
                                className="block w-full truncate pl-6 text-left text-[13px] text-muted-foreground hover:text-foreground"
                                title={tab.url}
                                onClick={() => openBrowserUrlInNewTab(tab.url)}
                              >
                                {space.name}: {tab.title || tab.url}
                              </button>
                            )),
                          )
                        : null}
                    </li>
                  );
                })}
              </ul>
              <p className="mt-2 text-[13px] text-muted-foreground">
                {formatBytes(meta.usedBytes)} of {formatBytes(meta.quotaBytes)} used
              </p>
            </div>
          ) : null}

          {confirming === null ? (
            <div className="flex flex-wrap gap-2">
              <Button variant="outline" size="sm" data-testid="sync-show-secret" disabled={busy || !status.hasKey} onClick={() => setConfirming("secret")}>
                Show recovery secret
              </Button>
              <Button variant="outline" size="sm" data-testid="sync-reset" disabled={busy || !status.hasKey} onClick={() => setConfirming("reset")}>
                Reset sync key
              </Button>
              <Button variant="outline" size="sm" data-testid="sync-disable" disabled={busy} onClick={() => setConfirming("disable")}>
                Turn off
              </Button>
            </div>
          ) : (
            <div data-testid="sync-confirm" className="rounded-md border border-border p-3 text-[13px]">
              {confirming === "secret" ? (
                <p className="mb-2">Show the recovery secret on screen? Anyone who sees it can read your synced data.</p>
              ) : confirming === "reset" ? (
                <p className="mb-2">
                  Make a new sync key? Synced data on the server is deleted and uploaded again from this device. Other
                  devices stop syncing until they get the new key.
                </p>
              ) : (
                <>
                  <p className="mb-2">Turn sync off on this device? Data on this device stays.</p>
                  <label className="mb-2 flex items-center gap-2">
                    <input
                      type="checkbox"
                      data-testid="sync-delete-server-data"
                      checked={deleteServerData}
                      onChange={(event) => setDeleteServerData(event.target.checked)}
                    />
                    Also delete synced data from the server (stops sync on every device)
                  </label>
                </>
              )}
              <div className="flex gap-2">
                <Button
                  size="sm"
                  data-testid="sync-confirm-yes"
                  disabled={busy}
                  onClick={() => {
                    const action = confirming;
                    setConfirming(null);
                    run(async () => {
                      if (action === "secret") setShownSecret(await getBrowserSyncRecoverySecret());
                      else if (action === "reset") setShownSecret(await resetBrowserSyncKey());
                      else await disableBrowserSync(deleteServerData);
                    },
                    action === "secret"
                      ? tr("Couldn't show the recovery secret.", "복구 암호를 표시하지 못했습니다.")
                      : action === "reset"
                        ? tr("Couldn't reset the sync key.", "동기화 키를 재설정하지 못했습니다.")
                        : tr("Couldn't turn off sync.", "동기화를 끄지 못했습니다."));
                  }}
                >
                  {confirming === "secret" ? "Show" : confirming === "reset" ? "Reset key" : "Turn off"}
                </Button>
                <Button size="sm" variant="outline" data-testid="sync-confirm-no" onClick={() => setConfirming(null)}>
                  Cancel
                </Button>
              </div>
            </div>
          )}
        </>
      )}
    </SettingsGroup>
  );
}
