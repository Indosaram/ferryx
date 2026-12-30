/** How long input typed after a paste waits for the clipboard to be read, counted from the paste. */
export const PASTE_READ_MAX_WAIT_MS = 10_000;

/** Puts the content in the place the paste took. Null: there is nothing to paste. */
export type SettlePaste = (send: (() => void) | null) => void;

export interface PendingPaste {
  readonly settle: SettlePaste;
  /** The clipboard holds an image: its upload may outlast the wait, and is then pasted late. */
  readonly keepWhenLate: () => void;
}

interface Entry {
  readonly isPaste: boolean;
  send: (() => void) | null;
  timer: ReturnType<typeof setTimeout> | null;
}

/**
 * The input of one pane from a paste whose content is still being read. The paste holds the place it
 * had when it was asked for, and what is typed after it waits. Empty whenever no paste is pending.
 */
export class PasteOrder {
  private entries: Entry[] = [];
  /** A paste brought nothing while input waited behind it. */
  private isPasteMissing = false;

  /**
   * @param onMissing A paste brought nothing although input waits behind it; called before that is sent.
   * @param onLate The clipboard was not read in time.
   */
  constructor(private readonly onMissing: () => void, private readonly onLate: () => void) {}

  public get isPending(): boolean {
    return this.entries.length > 0;
  }

  public reserve(): PendingPaste {
    let state: "waiting" | "late" | "over" = "waiting";
    let canBeLate = false;
    const entry: Entry = { isPaste: true, send: null, timer: null };
    const finish = (send: (() => void) | null) => {
      if (entry.timer) clearTimeout(entry.timer);
      entry.timer = null;
      entry.send = send ?? (() => {
        if (this.entries.length === 0) return;
        this.isPasteMissing = true;
        this.onMissing();
      });
      this.drain();
    };
    entry.timer = setTimeout(() => {
      state = canBeLate ? "late" : "over";
      if (!canBeLate) this.onLate();
      finish(null);
    }, PASTE_READ_MAX_WAIT_MS);
    this.entries.push(entry);
    return {
      settle: (send) => {
        const wasCancelled = state === "waiting" && !this.entries.includes(entry);
        if (state === "late") send?.();
        else if (state === "waiting" && !wasCancelled) finish(send);
        state = "over";
      },
      keepWhenLate: () => { canBeLate = true; },
    };
  }

  /** @param needsPaste Not sent when a paste before it brought nothing. */
  public defer(send: () => void, needsPaste = false): void {
    this.entries.push({ isPaste: false, send: () => { if (!needsPaste || !this.isPasteMissing) send(); }, timer: null });
  }

  /** Drops the pending pastes with all that waits for them. */
  public cancel(): void {
    for (const entry of this.entries) if (entry.timer) clearTimeout(entry.timer);
    this.entries = [];
    this.isPasteMissing = false;
  }

  /** The pane is left: a paste nothing waits for is still delivered; otherwise all of it is dropped. */
  public leave(): boolean {
    if (this.entries.every((entry) => entry.isPaste)) return false;
    this.cancel();
    return true;
  }

  private drain(): void {
    while (this.entries[0]?.send) this.entries.shift()?.send?.();
    if (this.entries.length === 0) this.isPasteMissing = false;
  }
}
