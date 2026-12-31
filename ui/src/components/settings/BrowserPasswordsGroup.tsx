import { useCallback, useEffect, useRef, useState } from "react";
import { Copy, Eye, EyeOff, KeyRound, Pencil, Trash2 } from "lucide-react";

import { extractBrowserErrorCode } from "../../lib/browserTauri";
import {
  browserErrorText,
  isRawBrowserErrorCode,
  VAULT_UNAVAILABLE_CODE,
  VAULT_UNAVAILABLE_TEXT,
} from "../../lib/browserErrorText";
import {
  deleteVaultItem,
  generateVaultPassword,
  getVaultStatus,
  listVaultItems,
  revealVaultPassword,
  updateVaultItem,
  type GeneratedPassword,
  type VaultItemSummary,
  type VaultStatus,
} from "../../lib/browserVault";
import { copyTextToClipboard } from "../../lib/clipboard";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { MicroButton, SettingsGroup } from "./primitives";

const MIN_LENGTH = 8;
const MAX_LENGTH = 128;
const DEFAULT_LENGTH = 20;
const SEARCH_DEBOUNCE_MS = 150;
const PASSWORD_PAGE_SIZE = 50;

function vaultError(failure: unknown, lead: string): PlainError {
  const code = extractBrowserErrorCode(failure);
  if (isRawBrowserErrorCode(code) && code !== "INTERNAL_ERROR" && code !== "UNKNOWN_ERROR") {
    const text = browserErrorText(code);
    if (text !== "Something went wrong.") {
      return { text, detail: errorDetail(failure) };
    }
  }
  return plainError(failure, lead);
}

/** Lists, edits and deletes the browser logins saved for this machine. */
export function BrowserPasswordsGroup() {
  const [status, setStatus] = useState<VaultStatus | null>(null);
  const [items, setItems] = useState<VaultItemSummary[]>([]);
  const [query, setQuery] = useState("");
  const [visibleLimit, setVisibleLimit] = useState(PASSWORD_PAGE_SIZE);
  const [revealed, setRevealed] = useState<Record<string, string>>({});
  const [editingId, setEditingId] = useState<string | null>(null);
  const [confirmingDeleteId, setConfirmingDeleteId] = useState<string | null>(null);
  const [draftUsername, setDraftUsername] = useState("");
  const [draftPassword, setDraftPassword] = useState("");
  const [error, setError] = useState<PlainError | string | null>(null);
  const [length, setLength] = useState(String(DEFAULT_LENGTH));
  const [generated, setGenerated] = useState<GeneratedPassword | null>(null);
  const listSeq = useRef(0);
  const searchTimerRef = useRef<number | null>(null);

  const fail = useCallback((failure: unknown, lead: string) => setError(vaultError(failure, lead)), []);

  const refresh = useCallback(
    (text: string) => {
      const seq = ++listSeq.current;
      const trimmed = text.trim();
      void listVaultItems(trimmed || undefined).then(
        (next) => {
          if (seq !== listSeq.current) return;
          setItems(next);
          setVisibleLimit(PASSWORD_PAGE_SIZE);
          setError(null);
        },
        (failure: unknown) => {
          if (seq === listSeq.current) {
            fail(failure, tr("Couldn't load saved passwords.", "저장된 비밀번호를 불러오지 못했습니다."));
          }
        },
      );
    },
    [fail],
  );

  const scheduleRefresh = useCallback(
    (text: string) => {
      if (searchTimerRef.current !== null) {
        window.clearTimeout(searchTimerRef.current);
      }
      searchTimerRef.current = window.setTimeout(() => {
        searchTimerRef.current = null;
        refresh(text);
      }, SEARCH_DEBOUNCE_MS);
    },
    [refresh],
  );

  useEffect(() => {
    let cancelled = false;
    void getVaultStatus().then(
      (next) => {
        if (cancelled) return;
        setStatus(next);
        if (next.available) refresh("");
      },
      (failure: unknown) => {
        if (!cancelled) {
          const errorCode = extractBrowserErrorCode(failure);
          const detail = errorDetail(failure);
          setStatus({ available: false, backend: "unsupported", error: detail ?? undefined, errorCode });
        }
      },
    );
    return () => {
      cancelled = true;
      listSeq.current += 1;
      if (searchTimerRef.current !== null) {
        window.clearTimeout(searchTimerRef.current);
        searchTimerRef.current = null;
      }
    };
  }, [refresh]);

  if (status === null) return null;

  // A missing keyring is an environment fact, not a failure: explain it in plain words.
  const noKeyring =
    !status.available &&
    (!status.error || status.error === VAULT_UNAVAILABLE_CODE || status.errorCode === VAULT_UNAVAILABLE_CODE);

  const toggleReveal = (id: string) => {
    if (id in revealed) {
      setRevealed(({ [id]: _hidden, ...rest }) => rest);
      return;
    }
    setError(null);
    void revealVaultPassword(id).then(
      (password) => setRevealed((prev) => ({ ...prev, [id]: password })),
      (failure: unknown) => fail(failure, tr("Couldn't show that password.", "비밀번호를 표시하지 못했습니다.")),
    );
  };

  const copyPassword = (id: string) => {
    setError(null);
    void revealVaultPassword(id).then(
      async (password) => {
        if (!(await copyTextToClipboard(password))) {
          setError(tr("Couldn't copy to the clipboard.", "클립보드에 복사하지 못했습니다."));
        }
      },
      (failure: unknown) => fail(failure, tr("Couldn't copy that password.", "비밀번호를 복사하지 못했습니다.")),
    );
  };

  const startEdit = (item: VaultItemSummary) => {
    setEditingId(item.id);
    setDraftUsername(item.username);
    setDraftPassword("");
    setError(null);
  };

  const saveEdit = (id: string) => {
    setError(null);
    void updateVaultItem(id, draftUsername, draftPassword || null).then(
      (updated) => {
        setItems((prev) => prev.map((item) => (item.id === id ? updated : item)));
        setRevealed(({ [id]: _stale, ...rest }) => rest);
        setEditingId(null);
      },
      (failure: unknown) => fail(failure, tr("Couldn't save changes to that login.", "로그인 변경 사항을 저장하지 못했습니다.")),
    );
  };

  const remove = (id: string) => {
    setError(null);
    void deleteVaultItem(id).then(
      () => {
        setItems((prev) => prev.filter((item) => item.id !== id));
        setRevealed(({ [id]: _removed, ...rest }) => rest);
        setConfirmingDeleteId((prev) => (prev === id ? null : prev));
        if (editingId === id) setEditingId(null);
      },
      (failure: unknown) => fail(failure, tr("Couldn't delete that saved login.", "저장된 로그인을 삭제하지 못했습니다.")),
    );
  };

  const generate = () => {
    const parsed = Number.parseInt(length, 10);
    const clamped = Number.isFinite(parsed) ? Math.min(MAX_LENGTH, Math.max(MIN_LENGTH, parsed)) : DEFAULT_LENGTH;
    setLength(String(clamped));
    setError(null);
    void generateVaultPassword({ length: clamped }).then(
      setGenerated,
      (failure: unknown) => fail(failure, tr("Couldn't generate a password.", "비밀번호를 생성하지 못했습니다.")),
    );
  };

  const unavailableError = vaultError(
    { code: status.errorCode, message: status.error },
    tr("Couldn't open saved passwords.", "저장된 비밀번호를 열지 못했습니다."),
  );

  const unavailableNotice = noKeyring ? (
    <div role="status" data-testid="vault-unavailable" className="text-[13px] text-muted-foreground">
      {tr(
        VAULT_UNAVAILABLE_TEXT,
        "저장된 비밀번호를 사용하려면 시스템 키링(키체인, 자격 증명 관리자 또는 Secret Service/KWallet)이 필요합니다. 이 세션에서는 사용할 수 없습니다.",
      )}
    </div>
  ) : (
    <ErrorNote error={unavailableError} className="text-[13px]" data-testid="vault-unavailable" />
  );

  const visibleItems = items.length > visibleLimit ? items.slice(0, visibleLimit) : items;

  const loginsBody = (
      <div className="flex flex-col gap-3">
        <Input
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            scheduleRefresh(event.target.value);
          }}
          placeholder="Search saved passwords"
          aria-label="Search saved passwords"
          data-testid="vault-search"
          className="h-8 text-[13px]"
        />

        {items.length === 0 ? (
          <div data-testid="vault-empty" className="py-3 text-center text-[13px] text-muted-foreground">
            No saved passwords.
          </div>
        ) : (
          <div className="divide-y divide-border">
            {visibleItems.map((item) => {
              const editing = editingId === item.id;
              return (
                <div key={item.id} data-testid="vault-row" className="flex flex-col gap-1.5 py-2.5">
                  <div className="flex items-center gap-3">
                    <KeyRound className="size-4 shrink-0 text-muted-foreground" />
                    <div className="min-w-0 flex-1">
                      <div className="truncate text-[14px] font-medium">{item.origin}</div>
                      <div className="truncate text-[13px] text-muted-foreground">{item.username}</div>
                      {item.id in revealed ? (
                        <div data-testid="vault-password" className="truncate font-mono text-[13px]">
                          {revealed[item.id]}
                        </div>
                      ) : null}
                    </div>
                    <MicroButton
                      type="button"
                      variant="outline"
                      onClick={() => toggleReveal(item.id)}
                      className="gap-1"
                      data-testid="vault-reveal"
                    >
                      {item.id in revealed ? <EyeOff className="size-3" /> : <Eye className="size-3" />}
                      {item.id in revealed ? "Hide" : "Show"}
                    </MicroButton>
                    <MicroButton
                      type="button"
                      variant="outline"
                      onClick={() => copyPassword(item.id)}
                      className="gap-1"
                      data-testid="vault-copy"
                    >
                      <Copy className="size-3" /> Copy
                    </MicroButton>
                    <MicroButton
                      type="button"
                      variant="outline"
                      onClick={() => startEdit(item)}
                      className="gap-1"
                      data-testid="vault-edit"
                    >
                      <Pencil className="size-3" /> Edit
                    </MicroButton>
                    {confirmingDeleteId === item.id ? (
                      <div className="flex items-center gap-1">
                        <span className="text-[13px] text-muted-foreground">Delete?</span>
                        <MicroButton
                          type="button"
                          variant="destructive"
                          onClick={() => {
                            setConfirmingDeleteId(null);
                            remove(item.id);
                          }}
                          data-testid="vault-delete-confirm"
                          aria-label="Confirm delete"
                        >
                          Yes
                        </MicroButton>
                        <MicroButton
                          type="button"
                          variant="ghost"
                          onClick={() => setConfirmingDeleteId(null)}
                          data-testid="vault-delete-cancel"
                        >
                          No
                        </MicroButton>
                      </div>
                    ) : (
                      <MicroButton
                        type="button"
                        variant="outline"
                        onClick={() => setConfirmingDeleteId(item.id)}
                        className="gap-1"
                        data-testid="vault-delete"
                      >
                        <Trash2 className="size-3" /> Delete
                      </MicroButton>
                    )}
                  </div>
                  {editing ? (
                    <div className="flex items-center gap-1.5 pl-7">
                      <Input
                        value={draftUsername}
                        onChange={(event) => setDraftUsername(event.target.value)}
                        aria-label="Username"
                        placeholder="Username"
                        data-testid="vault-edit-username"
                        className="h-7 min-w-0 flex-1 text-[13px]"
                      />
                      <Input
                        type="password"
                        value={draftPassword}
                        onChange={(event) => setDraftPassword(event.target.value)}
                        aria-label="New password"
                        placeholder="New password (blank keeps current)"
                        autoComplete="new-password"
                        data-testid="vault-edit-password"
                        className="h-7 min-w-0 flex-1 text-[13px]"
                      />
                      <MicroButton
                        type="button"
                        variant="outline"
                        onClick={() => saveEdit(item.id)}
                        data-testid="vault-edit-save"
                      >
                        Save
                      </MicroButton>
                      <MicroButton
                        type="button"
                        variant="ghost"
                        onClick={() => setEditingId(null)}
                        data-testid="vault-edit-cancel"
                      >
                        Cancel
                      </MicroButton>
                    </div>
                  ) : null}
                </div>
              );
            })}
            {items.length > visibleLimit ? (
              <div className="py-2 text-center">
                <MicroButton
                  type="button"
                  variant="outline"
                  onClick={() => setVisibleLimit((prev) => prev + PASSWORD_PAGE_SIZE)}
                  data-testid="vault-show-more"
                >
                  Show more ({items.length - visibleLimit} remaining)
                </MicroButton>
              </div>
            ) : null}
          </div>
        )}

        <div className="flex items-center gap-1.5 border-t border-border pt-3">
          <Input
            type="number"
            min={MIN_LENGTH}
            max={MAX_LENGTH}
            value={length}
            onChange={(event) => setLength(event.target.value)}
            aria-label="Generated password length"
            data-testid="vault-generate-length"
            className="h-7 w-20 text-[13px]"
          />
          <MicroButton
            type="button"
            variant="outline"
            onClick={generate}
            data-testid="vault-generate"
          >
            Generate
          </MicroButton>
          {generated ? (
            <>
              <span data-testid="vault-generated" className="min-w-0 flex-1 truncate font-mono text-[13px]">
                {generated.password}
              </span>
              <MicroButton
                type="button"
                variant="outline"
                onClick={() => {
                  void copyTextToClipboard(generated.password).then((ok) => {
                    if (!ok) setError(tr("Couldn't copy to the clipboard.", "클립보드에 복사하지 못했습니다."));
                  });
                }}
                className="gap-1"
                data-testid="vault-generated-copy"
              >
                <Copy className="size-3" /> Copy
              </MicroButton>
            </>
          ) : null}
        </div>

        {error ? (
          <ErrorNote error={error} className="text-[13px]" />
        ) : null}
      </div>
  );

  return (
    <div id="browser-passwords" className="scroll-mt-4">
      <SettingsGroup
        title="Passwords"
        description="Logins saved by the built-in browser for this machine."
      >
        <div className="flex flex-col gap-3">
          {status.available ? loginsBody : unavailableNotice}
        </div>
      </SettingsGroup>
    </div>
  );
}
