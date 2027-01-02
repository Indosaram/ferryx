// Maho Sub-Profiles popover: multi-account ephemeral session isolation with
// TTL display, notes, and quick creation (`role="dialog"` with rect occlusion).

import {
  AlertCircle,
  Check,
  Clock,
  ExternalLink,
  LoaderCircle,
  Pencil,
  Trash2,
  UserPlus,
  Users,
  X,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from "react";
import { createPortal } from "react-dom";

import {
  createBrowserSubProfile,
  extractParityError,
  listBrowserSubProfiles,
  removeBrowserSubProfile,
  updateBrowserSubProfileNote,
  type BrowserSubProfile,
} from "../../../lib/browserParityIpc";
import { focusAppWebview } from "../../../lib/browserTauri";

const POPOVER_WIDTH = 320;
const POPOVER_ESTIMATED_HEIGHT = 360;
const VIEWPORT_MARGIN = 8;
const POPOVER_OFFSET_Y = 4;

function computePopoverPosition(
  trigger: HTMLElement,
  popover: HTMLElement | null,
): { left: number; top: number } {
  const rect = trigger.getBoundingClientRect();
  const viewportWidth = typeof window !== "undefined" ? window.innerWidth : 1024;
  const viewportHeight = typeof window !== "undefined" ? window.innerHeight : 768;
  const width = popover?.offsetWidth || Math.min(POPOVER_WIDTH, Math.max(160, viewportWidth - VIEWPORT_MARGIN * 2));
  const height = popover?.offsetHeight || POPOVER_ESTIMATED_HEIGHT;

  const maxLeft = Math.max(VIEWPORT_MARGIN, viewportWidth - width - VIEWPORT_MARGIN);
  const left = Math.min(Math.max(VIEWPORT_MARGIN, rect.left), maxLeft);

  const belowTop = rect.bottom + POPOVER_OFFSET_Y;
  const aboveTop = rect.top - POPOVER_OFFSET_Y - height;
  const maxTop = Math.max(VIEWPORT_MARGIN, viewportHeight - height - VIEWPORT_MARGIN);
  const top = belowTop + height <= viewportHeight - VIEWPORT_MARGIN
    ? Math.max(VIEWPORT_MARGIN, belowTop)
    : aboveTop >= VIEWPORT_MARGIN
      ? aboveTop
      : Math.min(Math.max(VIEWPORT_MARGIN, belowTop), maxTop);

  return { left: Math.round(left), top: Math.round(top) };
}

export function formatSubProfileTtl(ttlRemainingMs: number): string {
  if (!Number.isFinite(ttlRemainingMs) || ttlRemainingMs <= 0) return "Expired";
  const totalMinutes = Math.ceil(ttlRemainingMs / 60_000);
  if (totalMinutes < 60) return `${totalMinutes}m left`;
  const hours = Math.floor(totalMinutes / 60);
  const mins = totalMinutes % 60;
  return mins > 0 ? `${hours}h ${mins}m left` : `${hours}h left`;
}

function isNavigableHttpUrl(url: string | null | undefined): url is string {
  return Boolean(url && /^https?:\/\//i.test(url.trim()));
}

export type MahoSubProfilesPopoverProps = {
  profileId?: string;
  currentUrl?: string | null;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  onOpenInSubProfile?: (subProfile: BrowserSubProfile, url: string) => void;
  listSubProfiles?: typeof listBrowserSubProfiles;
  createSubProfile?: typeof createBrowserSubProfile;
  updateSubProfileNote?: typeof updateBrowserSubProfileNote;
  removeSubProfile?: typeof removeBrowserSubProfile;
};

export function MahoSubProfilesPopover({
  profileId = "default",
  currentUrl = null,
  open: controlledOpen,
  onOpenChange,
  onOpenInSubProfile,
  listSubProfiles = listBrowserSubProfiles,
  createSubProfile = createBrowserSubProfile,
  updateSubProfileNote = updateBrowserSubProfileNote,
  removeSubProfile = removeBrowserSubProfile,
}: MahoSubProfilesPopoverProps) {
  const [internalOpen, setInternalOpen] = useState(false);
  const open = controlledOpen ?? internalOpen;
  const setOpen = useCallback(
    (next: boolean) => {
      setInternalOpen(next);
      onOpenChange?.(next);
    },
    [onOpenChange],
  );

  const [subProfiles, setSubProfiles] = useState<BrowserSubProfile[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busyNames, setBusyNames] = useState<Set<string>>(() => new Set());

  const [nameDraft, setNameDraft] = useState("");
  const [noteDraft, setNoteDraft] = useState("");
  const [creating, setCreating] = useState(false);

  const [editingName, setEditingName] = useState<string | null>(null);
  const [editingNoteDraft, setEditingNoteDraft] = useState("");
  const [position, setPosition] = useState<{ left: number; top: number }>({
    left: VIEWPORT_MARGIN,
    top: VIEWPORT_MARGIN,
  });

  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const reqIdRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqIdRef.current += 1;
    };
  }, []);

  const updatePosition = useCallback(() => {
    if (!triggerRef.current) return;
    setPosition(computePopoverPosition(triggerRef.current, popoverRef.current));
  }, []);

  const load = useCallback(async () => {
    const reqId = ++reqIdRef.current;
    setLoading(true);
    setError(null);
    try {
      const items = await listSubProfiles(profileId);
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setSubProfiles(items);
    } catch (err) {
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setError(extractParityError(err, "Could not load sub-profiles.").message);
    } finally {
      if (mountedRef.current && reqId === reqIdRef.current) {
        setLoading(false);
      }
    }
  }, [listSubProfiles, profileId]);

  useEffect(() => {
    void load();
  }, [load]);

  useLayoutEffect(() => {
    if (!open) return;
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
    };
  }, [open, subProfiles.length, updatePosition]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    void load();
    popoverRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => {
        if (cancelled) return;
        const pop = popoverRef.current;
        if (pop && !pop.contains(document.activeElement)) {
          pop.focus();
        }
      });

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      setOpen(false);
    };
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (popoverRef.current && target && popoverRef.current.contains(target)) return;
      if (triggerRef.current && target && triggerRef.current.contains(target)) return;
      setOpen(false);
    };

    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => {
      cancelled = true;
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("pointerdown", onPointerDown, true);
    };
  }, [load, open, setOpen]);

  const handleCreate = async (event: FormEvent) => {
    event.preventDefault();
    const cleanedName = nameDraft.trim();
    if (!cleanedName || creating) return;
    reqIdRef.current += 1;
    setCreating(true);
    setError(null);
    try {
      const created = await createSubProfile(profileId, cleanedName, noteDraft.trim() || undefined);
      if (!mountedRef.current) return;
      setSubProfiles((current) => [created, ...current.filter((item) => item.name !== created.name)]);
      setNameDraft("");
      setNoteDraft("");
      if (isNavigableHttpUrl(currentUrl)) {
        onOpenInSubProfile?.(created, currentUrl);
      }
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not create sub-profile.").message);
    } finally {
      if (mountedRef.current) setCreating(false);
    }
  };

  const handleSaveNote = async (name: string) => {
    reqIdRef.current += 1;
    setBusyNames((prev) => new Set(prev).add(name));
    setError(null);
    try {
      const updated = await updateSubProfileNote(profileId, name, editingNoteDraft);
      if (!mountedRef.current) return;
      setSubProfiles((current) => current.map((item) => (item.name === updated.name ? updated : item)));
      setEditingName(null);
      setEditingNoteDraft("");
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not update note.").message);
    } finally {
      if (mountedRef.current) {
        setBusyNames((prev) => {
          const next = new Set(prev);
          next.delete(name);
          return next;
        });
      }
    }
  };

  const handleRemove = async (name: string) => {
    reqIdRef.current += 1;
    setBusyNames((prev) => new Set(prev).add(name));
    setError(null);
    try {
      await removeSubProfile(profileId, name);
      if (!mountedRef.current) return;
      setSubProfiles((current) => current.filter((item) => item.name !== name));
      if (editingName === name) setEditingName(null);
    } catch (err) {
      if (!mountedRef.current) return;
      setError(extractParityError(err, "Could not remove sub-profile.").message);
    } finally {
      if (mountedRef.current) {
        setBusyNames((prev) => {
          const next = new Set(prev);
          next.delete(name);
          return next;
        });
      }
    }
  };

  const navigableUrl = isNavigableHttpUrl(currentUrl) ? currentUrl : null;

  const dialog = (
    <div
      ref={popoverRef}
      role="dialog"
      aria-label="Sub-profiles"
      data-testid="maho-subprofiles-popover"
      data-native-terminal-occlusion="rect"
      tabIndex={-1}
      style={{ position: "fixed", left: `${position.left}px`, top: `${position.top}px` }}
      className="fixed z-50 w-80 max-w-[calc(100vw-1rem)] max-h-[calc(100vh-1rem)] overflow-y-auto rounded-lg border border-border bg-popover text-popover-foreground shadow-lg outline-none"
    >
          <div className="flex items-center justify-between border-b border-border px-3 py-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold">
              <Users className="size-3.5 text-muted-foreground" aria-hidden="true" />
              <span>Sub-profiles</span>
              <span className="rounded-full bg-muted px-1.5 py-0.5 text-[9px] font-medium text-muted-foreground">
                {profileId}
              </span>
            </div>
            <button
              type="button"
              aria-label="Close sub-profiles"
              onClick={() => setOpen(false)}
              className="inline-flex size-5 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <X className="size-3.5" aria-hidden="true" />
            </button>
          </div>

          {error ? (
            <div
              role="alert"
              data-testid="maho-subprofiles-error"
              className="flex items-start gap-1.5 border-b border-border bg-destructive/10 px-3 py-2 text-[11px] text-destructive"
            >
              <AlertCircle className="mt-0.5 size-3 shrink-0" aria-hidden="true" />
              <span>{error}</span>
            </div>
          ) : null}

          <div className="flex flex-col gap-3 p-3">
            <form
              onSubmit={(event) => void handleCreate(event)}
              data-testid="maho-subprofiles-create-form"
              className="flex flex-col gap-1.5 rounded-md border border-border/70 bg-muted/30 p-2"
            >
              <div className="text-[11px] font-medium">New ephemeral session</div>
              <input
                type="text"
                aria-label="Sub-profile name"
                placeholder="Account label (e.g. Staging admin)"
                value={nameDraft}
                onChange={(event) => setNameDraft(event.target.value)}
                className="h-7 rounded-md border border-border bg-background px-2 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
              />
              <input
                type="text"
                aria-label="Sub-profile note"
                placeholder="Optional note (never stores passwords)"
                value={noteDraft}
                onChange={(event) => setNoteDraft(event.target.value)}
                className="h-7 rounded-md border border-border bg-background px-2 text-xs text-foreground outline-none focus:ring-1 focus:ring-ring"
              />
              <button
                type="submit"
                disabled={!nameDraft.trim() || creating}
                data-testid="maho-subprofiles-create-submit"
                className="inline-flex h-7 items-center justify-center gap-1.5 rounded-md bg-primary px-2.5 text-[11px] font-medium text-primary-foreground transition-opacity disabled:opacity-40"
              >
                {creating ? (
                  <LoaderCircle className="size-3 animate-spin" aria-hidden="true" />
                ) : (
                  <UserPlus className="size-3" aria-hidden="true" />
                )}
                <span>{navigableUrl ? "Create & open current URL" : "Create sub-profile"}</span>
              </button>
            </form>

            <div className="max-h-52 overflow-y-auto">
              {loading && subProfiles.length === 0 ? (
                <div className="flex items-center justify-center gap-1.5 py-4 text-[11px] text-muted-foreground">
                  <LoaderCircle className="size-3.5 animate-spin" aria-hidden="true" />
                  <span>Loading sub-profiles…</span>
                </div>
              ) : subProfiles.length === 0 ? (
                <p
                  data-testid="maho-subprofiles-empty"
                  className="py-3 text-center text-[11px] text-muted-foreground"
                >
                  No active ephemeral sub-profiles.
                </p>
              ) : (
                <ul aria-label="Active sub-profiles" className="space-y-1.5">
                  {subProfiles.map((item) => {
                    const isEditing = editingName === item.name;
                    const isBusy = busyNames.has(item.name);
                    return (
                      <li
                        key={`${item.profileId}:${item.name}`}
                        data-testid={`maho-subprofile-row-${item.name}`}
                        className="flex flex-col gap-1.5 rounded-md border border-border/60 bg-muted/30 p-2"
                      >
                        <div className="flex items-start justify-between gap-2">
                          <div className="min-w-0 flex-1">
                            <div className="flex items-center gap-1.5">
                              <span className="truncate text-xs font-medium">{item.name}</span>
                              <span className="inline-flex items-center gap-0.5 rounded bg-muted px-1 py-0.5 text-[9px] font-medium text-muted-foreground">
                                <Clock className="size-2.5" aria-hidden="true" />
                                {formatSubProfileTtl(item.ttlRemainingMs)}
                              </span>
                            </div>
                            {!isEditing && item.note ? (
                              <p
                                data-testid={`maho-subprofile-note-${item.name}`}
                                className="mt-0.5 truncate text-[10px] text-muted-foreground"
                              >
                                {item.note}
                              </p>
                            ) : null}
                          </div>

                          <div className="flex shrink-0 items-center gap-0.5">
                            {navigableUrl && onOpenInSubProfile ? (
                              <button
                                type="button"
                                aria-label={`Open current URL in ${item.name}`}
                                title="Open current URL in this sub-profile"
                                disabled={isBusy}
                                onClick={() => {
                                  onOpenInSubProfile(item, navigableUrl);
                                  setOpen(false);
                                }}
                                className="inline-flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
                              >
                                <ExternalLink className="size-3" aria-hidden="true" />
                              </button>
                            ) : null}
                            <button
                              type="button"
                              aria-label={`Edit note for ${item.name}`}
                              title="Edit note"
                              disabled={isBusy}
                              onClick={() => {
                                setEditingName(item.name);
                                setEditingNoteDraft(item.note ?? "");
                              }}
                              className="inline-flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
                            >
                              <Pencil className="size-3" aria-hidden="true" />
                            </button>
                            <button
                              type="button"
                              aria-label={`Remove ${item.name}`}
                              title="Remove sub-profile"
                              disabled={isBusy}
                              onClick={() => void handleRemove(item.name)}
                              className="inline-flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-destructive/15 hover:text-destructive disabled:opacity-40"
                            >
                              <Trash2 className="size-3" aria-hidden="true" />
                            </button>
                          </div>
                        </div>

                        {isEditing ? (
                          <div className="flex items-center gap-1">
                            <input
                              type="text"
                              aria-label={`Note for ${item.name}`}
                              value={editingNoteDraft}
                              onChange={(event) => setEditingNoteDraft(event.target.value)}
                              className="h-6 min-w-0 flex-1 rounded border border-border bg-background px-1.5 text-[11px] text-foreground outline-none focus:ring-1 focus:ring-ring"
                            />
                            <button
                              type="button"
                              aria-label={`Save note for ${item.name}`}
                              disabled={isBusy}
                              onClick={() => void handleSaveNote(item.name)}
                              className="inline-flex size-6 items-center justify-center rounded bg-primary text-primary-foreground disabled:opacity-40"
                            >
                              <Check className="size-3" aria-hidden="true" />
                            </button>
                            <button
                              type="button"
                              aria-label="Cancel note edit"
                              onClick={() => setEditingName(null)}
                              className="inline-flex size-6 items-center justify-center rounded text-muted-foreground hover:bg-accent"
                            >
                              <X className="size-3" aria-hidden="true" />
                            </button>
                          </div>
                        ) : null}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          </div>
        </div>
  );

  return (
    <div className="relative inline-flex">
      <button
        ref={triggerRef}
        type="button"
        aria-label={subProfiles.length > 0 ? `Sub-profiles (${subProfiles.length} active)` : "Sub-profiles"}
        aria-haspopup="dialog"
        aria-expanded={open}
        title="Multi-account sub-profiles"
        data-testid="maho-subprofiles-trigger"
        onClick={() => setOpen(!open)}
        className="relative inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] text-muted-foreground transition-colors hover:bg-[var(--surface-hover)] hover:text-foreground"
      >
        <Users className="size-3.5" aria-hidden="true" />
        {subProfiles.length > 0 ? (
          <span
            data-testid="maho-subprofiles-badge"
            className="rounded-full bg-primary/15 px-1 text-[9px] font-semibold leading-tight text-primary"
          >
            {subProfiles.length}
          </span>
        ) : null}
      </button>

      {open && typeof document !== "undefined" ? createPortal(dialog, document.body) : null}
    </div>
  );
}
