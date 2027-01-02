import { MailError } from "../data/errors";
import type { ComposeClock, InlineImageReader } from "./ports";

export const RICH_TEXT_DEBOUNCE_MS = 150;
export const MAX_INLINE_IMAGE_BYTES = 2 * 1024 * 1024;

export type PlatformKind = "desktop" | "mobile";

export type RichTextFormat =
  | "bold"
  | "italic"
  | "strike"
  | "link"
  | "bulletList"
  | "orderedList"
  | "blockquote";

export interface ToolbarVisibility {
  readonly bold: boolean;
  readonly italic: boolean;
  readonly link: boolean;
  readonly image: boolean;
  readonly bulletList: boolean;
  readonly orderedList: boolean;
  readonly strike: boolean;
  readonly blockquote: boolean;
  readonly undo: boolean;
  readonly redo: boolean;
  readonly separators: boolean;
}

/**
 * Computes toolbar visibility for desktop vs mobile.
 * CHECK: Contract Section 1 states desktop-only controls include Undo/Redo (`showUndo = !mobile`),
 * but Defect #6 explicitly lists "Mobile hides Undo/Redo" under "Defects not to copy".
 * Undo and Redo are therefore kept visible on mobile here.
 */
export function getToolbarVisibility(platform: PlatformKind): ToolbarVisibility {
  const desktop = platform === "desktop";
  return {
    bold: true,
    italic: true,
    link: true,
    image: true,
    bulletList: true,
    orderedList: true,
    strike: desktop,
    blockquote: desktop,
    undo: true,
    redo: true,
    separators: desktop,
  };
}

export type ActiveFormats = Readonly<Record<RichTextFormat, boolean>>;

export const EMPTY_ACTIVE_FORMATS: ActiveFormats = {
  bold: false,
  italic: false,
  strike: false,
  link: false,
  bulletList: false,
  orderedList: false,
  blockquote: false,
};

// ---------------------------------------------------------------------------
// Link bar state & URL validation (fixes Defects #1 and #4)
// ---------------------------------------------------------------------------

export type LinkValidation =
  | { readonly kind: "unset" }
  | { readonly kind: "set"; readonly href: string }
  | { readonly kind: "invalid"; readonly reason: "DISALLOWED_SCHEME" | "MALFORMED_URL" };

const ALLOWED_LINK_SCHEMES = new Set(["https:", "http:", "mailto:"]);

/**
 * Validates and normalizes a link URL before applying it to the editor.
 * Fixes Defect #1 (unvalidated `javascript:` URLs).
 * CHECK: Bare hostnames without a scheme (e.g. `example.com`) are rejected as `MALFORMED_URL`.
 * Confirm whether bare domains should be auto-prefixed with `https://` instead.
 */
export function validateLinkUrl(raw: string): LinkValidation {
  const trimmed = raw.trim();
  if (trimmed === "") {
    return { kind: "unset" };
  }
  // Reject ASCII control chars or embedded whitespace that can smuggle schemes.
  if (/[\u0000-\u001f\u007f\s]/.test(trimmed)) {
    return { kind: "invalid", reason: "MALFORMED_URL" };
  }
  const schemeMatch = /^([a-zA-Z][a-zA-Z0-9+.-]*:)/.exec(trimmed);
  if (!schemeMatch || !schemeMatch[1]) {
    return { kind: "invalid", reason: "MALFORMED_URL" };
  }
  const scheme = schemeMatch[1].toLowerCase();
  if (!ALLOWED_LINK_SCHEMES.has(scheme)) {
    return { kind: "invalid", reason: "DISALLOWED_SCHEME" };
  }
  if (scheme === "mailto:") {
    const address = trimmed.slice("mailto:".length);
    return address.length > 0 && address.includes("@")
      ? { kind: "set", href: trimmed }
      : { kind: "invalid", reason: "MALFORMED_URL" };
  }
  try {
    const parsed = new URL(trimmed);
    if (!ALLOWED_LINK_SCHEMES.has(parsed.protocol)) {
      return { kind: "invalid", reason: "DISALLOWED_SCHEME" };
    }
    return { kind: "set", href: parsed.toString() };
  } catch {
    return { kind: "invalid", reason: "MALFORMED_URL" };
  }
}

export interface LinkBarState {
  readonly open: boolean;
  readonly draftUrl: string;
  readonly error: "DISALLOWED_SCHEME" | "MALFORMED_URL" | null;
}

export const INITIAL_LINK_BAR_STATE: LinkBarState = {
  open: false,
  draftUrl: "",
  error: null,
};

export type LinkBarAction =
  | { readonly type: "open"; readonly currentHref: string | null }
  | { readonly type: "change"; readonly value: string }
  | { readonly type: "escape" }
  | { readonly type: "cancel" }
  | { readonly type: "submit" };

export interface LinkBarReduction {
  readonly state: LinkBarState;
  readonly command: { readonly kind: "setLink"; readonly href: string } | { readonly kind: "unsetLink" } | null;
}

/**
 * Single state-machine transition for the link bar.
 * Fixes Defect #4 by centralizing Escape/Cancel handling in one reducer.
 */
export function reduceLinkBar(state: LinkBarState, action: LinkBarAction): LinkBarReduction {
  switch (action.type) {
    case "open":
      return {
        state: { open: true, draftUrl: action.currentHref ?? "", error: null },
        command: null,
      };
    case "change":
      return {
        state: { ...state, draftUrl: action.value, error: null },
        command: null,
      };
    case "escape":
    case "cancel":
      return {
        state: INITIAL_LINK_BAR_STATE,
        command: null,
      };
    case "submit": {
      const checked = validateLinkUrl(state.draftUrl);
      if (checked.kind === "unset") {
        return { state: INITIAL_LINK_BAR_STATE, command: { kind: "unsetLink" } };
      }
      if (checked.kind === "set") {
        return { state: INITIAL_LINK_BAR_STATE, command: { kind: "setLink", href: checked.href } };
      }
      return {
        state: { ...state, error: checked.reason },
        command: null,
      };
    }
  }
}

// ---------------------------------------------------------------------------
// Inline image validation & async read (fixes Defect #3)
// ---------------------------------------------------------------------------

export interface InlineImageCandidate {
  readonly fileId: string;
  readonly fileName: string;
  readonly sizeBytes: number;
  readonly mimeType: string;
}

export type InlineImageResult =
  | { readonly ok: true; readonly src: string; readonly alt: string }
  | { readonly ok: false; readonly errorKey: "compose.imageTooLarge" | "compose.imageReadFailed" | "compose.invalidImageType"; readonly error: MailError };

export function stripFileExtension(fileName: string): string {
  return fileName.replace(/\.[^.]+$/, "");
}

export function validateInlineImage(candidate: InlineImageCandidate): InlineImageResult | null {
  if (!candidate.mimeType.toLowerCase().startsWith("image/")) {
    return {
      ok: false,
      errorKey: "compose.invalidImageType",
      error: new MailError("IMAGE_INVALID_TYPE", "Only image files can be inserted inline"),
    };
  }
  if (candidate.sizeBytes > MAX_INLINE_IMAGE_BYTES) {
    return {
      ok: false,
      errorKey: "compose.imageTooLarge",
      error: new MailError("IMAGE_TOO_LARGE", "Inline image exceeds 2 MB limit", {
        maxBytes: MAX_INLINE_IMAGE_BYTES,
        actualBytes: candidate.sizeBytes,
      }),
    };
  }
  return null;
}

/**
 * Validates and reads an inline image as a base64 data URL with unmount/disposal protection.
 * Fixes Defect #3 (missing error handler and unmount guard on async `FileReader`).
 */
export async function loadInlineImage(
  candidate: InlineImageCandidate,
  reader: InlineImageReader,
  isDisposed: () => boolean,
): Promise<InlineImageResult | null> {
  const precheck = validateInlineImage(candidate);
  if (precheck) return precheck;
  try {
    const dataUrl = await reader.readAsDataUrl(candidate.fileId);
    if (isDisposed()) return null;
    if (!dataUrl.startsWith("data:image/")) {
      return {
        ok: false,
        errorKey: "compose.invalidImageType",
        error: new MailError("IMAGE_INVALID_DATA_URL", "Image reader did not return an image data URL"),
      };
    }
    return {
      ok: true,
      src: dataUrl,
      alt: stripFileExtension(candidate.fileName),
    };
  } catch (err: unknown) {
    if (isDisposed()) return null;
    return {
      ok: false,
      errorKey: "compose.imageReadFailed",
      error: new MailError("IMAGE_READ_FAILED", err instanceof Error ? err.message : String(err)),
    };
  }
}

// ---------------------------------------------------------------------------
// Debounced content buffer & flush boundary (fixes Defect #2)
// ---------------------------------------------------------------------------

export interface RichTextFlushResult {
  readonly html: string;
  readonly flushed: boolean;
}

export interface RichTextBufferOptions {
  readonly clock: ComposeClock;
  readonly initialHtml: string;
  readonly debounceMs?: number;
  readonly onChange: (html: string) => void;
  readonly onPendingEdit?: () => void;
}

export interface RichTextBuffer {
  readonly hasPendingEdit: () => boolean;
  readonly currentHtml: () => string;
  /** Called on every local editor edit. */
  edit(nextHtml: string): void;
  /**
   * Called when external content arrives (e.g. draft reload or prop update).
   * Fixes Defect #2: ignores stale external updates while local edits are pending unless `force` is true.
   */
  applyExternalContent(externalHtml: string, options?: { readonly force?: boolean }): boolean;
  /** Synchronous flush for blur, unmount, save, send, or switch boundaries. */
  flush(): RichTextFlushResult;
  /** Unmount/teardown: flushes pending edits and cancels timers. */
  dispose(): RichTextFlushResult;
}

export function createRichTextBuffer(options: RichTextBufferOptions): RichTextBuffer {
  const debounceMs = options.debounceMs ?? RICH_TEXT_DEBOUNCE_MS;
  let lastCommittedHtml = options.initialHtml;
  let latestHtml = options.initialHtml;
  let pending = false;
  let cancelTimer: (() => void) | null = null;
  let disposed = false;

  function clearTimer(): void {
    if (cancelTimer !== null) {
      cancelTimer();
      cancelTimer = null;
    }
  }

  function flush(): RichTextFlushResult {
    clearTimer();
    if (!pending) {
      return { html: latestHtml, flushed: false };
    }
    pending = false;
    lastCommittedHtml = latestHtml;
    options.onChange(latestHtml);
    return { html: latestHtml, flushed: true };
  }

  return {
    hasPendingEdit: () => pending,
    currentHtml: () => latestHtml,
    edit(nextHtml: string): void {
      if (disposed) return;
      latestHtml = nextHtml;
      if (debounceMs <= 0) {
        clearTimer();
        pending = false;
        lastCommittedHtml = nextHtml;
        options.onChange(nextHtml);
        return;
      }
      const wasPending = pending;
      pending = true;
      if (!wasPending) {
        options.onPendingEdit?.();
      }
      clearTimer();
      cancelTimer = options.clock.after(debounceMs, () => {
        cancelTimer = null;
        if (disposed || !pending) return;
        pending = false;
        lastCommittedHtml = latestHtml;
        options.onChange(latestHtml);
      });
    },
    applyExternalContent(externalHtml: string, applyOpts?: { readonly force?: boolean }): boolean {
      if (disposed) return false;
      if (pending && !applyOpts?.force) {
        return false;
      }
      if (externalHtml === latestHtml && externalHtml === lastCommittedHtml) {
        return false;
      }
      clearTimer();
      pending = false;
      latestHtml = externalHtml;
      lastCommittedHtml = externalHtml;
      return true;
    },
    flush,
    dispose(): RichTextFlushResult {
      const result = flush();
      disposed = true;
      return result;
    },
  };
}

// ---------------------------------------------------------------------------
// Structural markers & Quote/Signature invariants (I1, I2, I3, Paste, Keys)
// ---------------------------------------------------------------------------

export type MahoBlockNode =
  | { readonly type: "paragraph"; readonly text: string }
  | { readonly type: "mahoQuoteHeader"; readonly id: string; readonly text: string }
  | { readonly type: "mahoSignature"; readonly children: readonly MahoBlockNode[] }
  | { readonly type: "blockquote"; readonly mahoQuote: string | null; readonly children: readonly MahoBlockNode[] }
  | { readonly type: "other"; readonly tag: string; readonly text: string };

export interface MahoDocument {
  readonly children: readonly MahoBlockNode[];
}

/** Path of child indices from document root to a block node. */
export type NodePath = readonly number[];

export interface CaretSelection {
  readonly kind: "caret";
  readonly path: NodePath;
  readonly offset: number;
}

export interface RangeSelection {
  readonly kind: "range";
  readonly anchorPath: NodePath;
  readonly anchorOffset: number;
  readonly headPath: NodePath;
  readonly headOffset: number;
}

export interface NodeSelection {
  readonly kind: "node";
  readonly path: NodePath;
}

export type EditorSelection = CaretSelection | RangeSelection | NodeSelection;

export function getNodeAtPath(doc: MahoDocument, path: NodePath): MahoBlockNode | null {
  let children: readonly MahoBlockNode[] = doc.children;
  let current: MahoBlockNode | undefined;
  for (const idx of path) {
    current = children[idx];
    if (!current) return null;
    if (current.type === "mahoSignature" || current.type === "blockquote") {
      children = current.children;
    } else {
      children = [];
    }
  }
  return current ?? null;
}

export function getAncestors(doc: MahoDocument, path: NodePath): readonly MahoBlockNode[] {
  const result: MahoBlockNode[] = [];
  let children: readonly MahoBlockNode[] = doc.children;
  for (let i = 0; i < path.length - 1; i++) {
    const idx = path[i];
    if (idx === undefined) break;
    const node = children[idx];
    if (!node) break;
    result.push(node);
    if (node.type === "mahoSignature" || node.type === "blockquote") {
      children = node.children;
    } else {
      break;
    }
  }
  return result;
}

/**
 * True if `path` is inside the user's own `mahoSignature` (not nested inside a quoted `blockquote`).
 * Fixes Defect #7 by walking all ancestors instead of assuming signature is always at depth 1.
 */
export function isInsideOwnSignature(doc: MahoDocument, path: NodePath): boolean {
  const ancestors = getAncestors(doc, path);
  let inBlockquote = false;
  for (const ancestor of ancestors) {
    if (ancestor.type === "blockquote") {
      inBlockquote = true;
    } else if (ancestor.type === "mahoSignature" && !inBlockquote) {
      return true;
    }
  }
  const target = getNodeAtPath(doc, path);
  return target?.type === "mahoSignature" && !inBlockquote;
}

function collectQuoteHeaders(
  nodes: readonly MahoBlockNode[],
  out: Map<string, string>,
): void {
  for (const node of nodes) {
    if (node.type === "mahoQuoteHeader") {
      out.set(node.id, node.text);
    } else if (node.type === "mahoSignature" || node.type === "blockquote") {
      collectQuoteHeaders(node.children, out);
    }
  }
}

/**
 * Invariant I1: surviving `mahoQuoteHeader` cannot have its text changed,
 * except emptying (`text === ""`), restoring from empty (`prevText === ""`), or whole-doc replacement.
 */
export function rewritesQuoteHeaderText(
  prevDoc: MahoDocument,
  nextDoc: MahoDocument,
  options?: { readonly wholeDocReplacement?: boolean },
): boolean {
  if (options?.wholeDocReplacement) return false;
  const prevHeaders = new Map<string, string>();
  const nextHeaders = new Map<string, string>();
  collectQuoteHeaders(prevDoc.children, prevHeaders);
  collectQuoteHeaders(nextDoc.children, nextHeaders);
  for (const [id, prevText] of prevHeaders.entries()) {
    const nextText = nextHeaders.get(id);
    if (nextText === undefined) continue;
    if (nextText === prevText || nextText === "" || prevText === "") continue;
    return true;
  }
  return false;
}

function countHeadersInOwnSignature(nodes: readonly MahoBlockNode[], inOwnSig: boolean, inQuote: boolean): number {
  let count = 0;
  for (const node of nodes) {
    if (node.type === "mahoQuoteHeader") {
      if (inOwnSig && !inQuote) count += 1;
    } else if (node.type === "mahoSignature") {
      count += countHeadersInOwnSignature(node.children, inOwnSig || !inQuote, inQuote);
    } else if (node.type === "blockquote") {
      count += countHeadersInOwnSignature(node.children, inOwnSig, true);
    }
  }
  return count;
}

/**
 * Invariant I3: edits cannot add a `mahoQuoteHeader` inside an own `mahoSignature`
 * (not nested inside a `blockquote`).
 */
export function addsQuoteHeaderToOwnSignature(prevDoc: MahoDocument, nextDoc: MahoDocument): boolean {
  const prevCount = countHeadersInOwnSignature(prevDoc.children, false, false);
  const nextCount = countHeadersInOwnSignature(nextDoc.children, false, false);
  return nextCount > prevCount;
}

export function isTransactionAllowed(
  prevDoc: MahoDocument,
  nextDoc: MahoDocument,
  options?: { readonly wholeDocReplacement?: boolean },
): boolean {
  return !rewritesQuoteHeaderText(prevDoc, nextDoc, options) && !addsQuoteHeaderToOwnSignature(prevDoc, nextDoc);
}

/**
 * Paste/drop sanitization: converts any pasted `mahoQuoteHeader` into a plain `paragraph`.
 */
export function stripQuoteHeadersFromSlice(nodes: readonly MahoBlockNode[]): readonly MahoBlockNode[] {
  return nodes.map((node): MahoBlockNode => {
    if (node.type === "mahoQuoteHeader") {
      return { type: "paragraph", text: node.text };
    }
    if (node.type === "mahoSignature") {
      return { type: "mahoSignature", children: stripQuoteHeadersFromSlice(node.children) };
    }
    if (node.type === "blockquote") {
      return { ...node, children: stripQuoteHeadersFromSlice(node.children) };
    }
    return node;
  });
}

interface FlatLeaf {
  readonly path: NodePath;
  readonly node: MahoBlockNode;
  readonly editable: boolean;
  readonly inOwnSignature: boolean;
}

function flattenLeaves(doc: MahoDocument): FlatLeaf[] {
  const leaves: FlatLeaf[] = [];
  function walk(nodes: readonly MahoBlockNode[], prefix: readonly number[]): void {
    for (let i = 0; i < nodes.length; i++) {
      const node = nodes[i];
      if (!node) continue;
      const path = [...prefix, i];
      if (node.type === "mahoSignature" || node.type === "blockquote") {
        walk(node.children, path);
      } else {
        const inOwnSig = isInsideOwnSignature(doc, path);
        const editable = node.type !== "mahoQuoteHeader" || node.text.length === 0;
        leaves.push({ path, node, editable, inOwnSignature: inOwnSig });
      }
    }
  }
  walk(doc.children, []);
  return leaves;
}

function pathEquals(a: NodePath, b: NodePath): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

/**
 * Finds the nearest editable leaf in the given direction without a hardcoded 64-node cap.
 * Fixes Defect #8.
 */
export function findNearestEditablePath(
  doc: MahoDocument,
  fromPath: NodePath,
  direction: 1 | -1,
  options?: { readonly excludeOwnSignature?: boolean },
): { readonly path: NodePath; readonly offset: number } | null {
  const leaves = flattenLeaves(doc);
  const startIdx = leaves.findIndex((leaf) => pathEquals(leaf.path, fromPath));
  if (startIdx < 0) return null;

  for (let idx = startIdx + direction; idx >= 0 && idx < leaves.length; idx += direction) {
    const leaf = leaves[idx];
    if (!leaf) continue;
    if (!leaf.editable) continue;
    if (options?.excludeOwnSignature && leaf.inOwnSignature) continue;
    const textLen = leaf.node.type === "paragraph" || leaf.node.type === "other" || leaf.node.type === "mahoQuoteHeader"
      ? leaf.node.text.length
      : 0;
    return { path: leaf.path, offset: direction === 1 ? 0 : textLen };
  }
  return null;
}

export interface RelocateCaretOptions {
  readonly pointerPlacement: boolean;
  readonly docChanged: boolean;
}

export interface RelocateCaretResult {
  readonly doc: MahoDocument;
  readonly selection: EditorSelection;
  readonly relocated: boolean;
}

function insertNodeAtRoot(doc: MahoDocument, index: number, node: MahoBlockNode): MahoDocument {
  const next = [...doc.children];
  next.splice(index, 0, node);
  return { children: next };
}

/**
 * Invariant I2: root transaction never leaves a collapsed caret in a non-empty `mahoQuoteHeader`
 * or a `NodeSelection` on a `mahoQuoteHeader`.
 * - Dragged range selection inside header is allowed.
 * - Collapsed caret inside empty header is allowed.
 * - Pointer click or NodeSelection returns caret to the side it came from; keyboard arrow crosses past header.
 * - If no editable position exists and `docChanged` is true, inserts a paragraph after header; never mutates doc on selection-only transaction.
 */
export function relocateCaretFromQuoteHeader(
  doc: MahoDocument,
  prevSelection: EditorSelection,
  nextSelection: EditorSelection,
  options: RelocateCaretOptions,
): RelocateCaretResult {
  if (nextSelection.kind === "range") {
    return { doc, selection: nextSelection, relocated: false };
  }

  const target = getNodeAtPath(doc, nextSelection.path);
  if (!target || target.type !== "mahoQuoteHeader") {
    return { doc, selection: nextSelection, relocated: false };
  }

  if (nextSelection.kind === "caret" && target.text.length === 0) {
    return { doc, selection: nextSelection, relocated: false };
  }

  const leaves = flattenLeaves(doc);
  const headerIdx = leaves.findIndex((leaf) => pathEquals(leaf.path, nextSelection.path));
  const prevPath = prevSelection.kind === "range" ? prevSelection.headPath : prevSelection.path;
  const prevIdx = leaves.findIndex((leaf) => pathEquals(leaf.path, prevPath));

  const onHeader = nextSelection.kind === "node";
  const sideReturn = onHeader || options.pointerPlacement;
  // Pointer/NodeSelection returns to the side it came from; keyboard crosses past.
  const forward = sideReturn ? prevIdx > headerIdx : prevIdx <= headerIdx;
  const primaryDir: 1 | -1 = forward ? 1 : -1;
  const fallbackDir: 1 | -1 = forward ? -1 : 1;

  const landed =
    findNearestEditablePath(doc, nextSelection.path, primaryDir) ??
    findNearestEditablePath(doc, nextSelection.path, fallbackDir);

  if (landed) {
    return {
      doc,
      selection: { kind: "caret", path: landed.path, offset: landed.offset },
      relocated: true,
    };
  }

  if (!options.docChanged) {
    return { doc, selection: nextSelection, relocated: false };
  }

  const rootIdx = nextSelection.path[0] ?? doc.children.length - 1;
  const insertIdx = Math.min(rootIdx + 1, doc.children.length);
  const nextDoc = insertNodeAtRoot(doc, insertIdx, { type: "paragraph", text: "" });
  return {
    doc: nextDoc,
    selection: { kind: "caret", path: [insertIdx], offset: 0 },
    relocated: true,
  };
}

// ---------------------------------------------------------------------------
// Quote/Header Keyboard Rules (Enter & Backspace)
// ---------------------------------------------------------------------------

export interface KeyboardRuleResult {
  readonly handled: boolean;
  readonly doc: MahoDocument;
  readonly selection: EditorSelection;
}

function updateChildrenAtParent(
  doc: MahoDocument,
  parentPath: NodePath,
  updater: (children: readonly MahoBlockNode[]) => readonly MahoBlockNode[],
): MahoDocument {
  if (parentPath.length === 0) {
    return { children: updater(doc.children) };
  }
  function rewrite(nodes: readonly MahoBlockNode[], depth: number): readonly MahoBlockNode[] {
    const targetIdx = parentPath[depth];
    return nodes.map((node, idx): MahoBlockNode => {
      if (idx !== targetIdx) return node;
      if (depth === parentPath.length - 1) {
        if (node.type === "mahoSignature" || node.type === "blockquote") {
          return { ...node, children: updater(node.children) };
        }
        return node;
      }
      if (node.type === "mahoSignature" || node.type === "blockquote") {
        return { ...node, children: rewrite(node.children, depth + 1) };
      }
      return node;
    });
  }
  return { children: rewrite(doc.children, 0) };
}

function getParentChildren(doc: MahoDocument, parentPath: NodePath): readonly MahoBlockNode[] | null {
  if (parentPath.length === 0) return doc.children;
  const parent = getNodeAtPath(doc, parentPath);
  if (!parent || (parent.type !== "mahoSignature" && parent.type !== "blockquote")) return null;
  return parent.children;
}

function isEnclosingQuotedBlockquote(doc: MahoDocument, path: NodePath): boolean {
  const ancestors = getAncestors(doc, path);
  for (let i = ancestors.length - 1; i >= 0; i--) {
    const ancestor = ancestors[i];
    if (ancestor && ancestor.type === "blockquote" && ancestor.mahoQuote !== null) {
      return true;
    }
  }
  return false;
}

/**
 * Handles `Enter` inside a `mahoQuoteHeader`:
 * inserts a plain `paragraph` before the header if `offset === 0`, else after it, and moves caret there.
 */
export function handleEnterInQuoteHeader(
  doc: MahoDocument,
  selection: CaretSelection,
): KeyboardRuleResult {
  const node = getNodeAtPath(doc, selection.path);
  if (!node || node.type !== "mahoQuoteHeader") {
    return { handled: false, doc, selection };
  }
  const parentPath = selection.path.slice(0, -1);
  const childIdx = selection.path[selection.path.length - 1];
  if (childIdx === undefined) {
    return { handled: false, doc, selection };
  }
  const insertIdx = selection.offset === 0 ? childIdx : childIdx + 1;
  const nextDoc = updateChildrenAtParent(doc, parentPath, (children) => {
    const copy = [...children];
    copy.splice(insertIdx, 0, { type: "paragraph", text: "" });
    return copy;
  });
  return {
    handled: true,
    doc: nextDoc,
    selection: { kind: "caret", path: [...parentPath, insertIdx], offset: 0 },
  };
}

/**
 * Handles `Backspace` rules for quote headers, adjacent empty lines, and quoted blockquotes.
 * Fixes Defect #7 by using `isInsideOwnSignature` instead of a depth-1 check.
 */
export function handleBackspaceInCompose(
  doc: MahoDocument,
  selection: CaretSelection,
): KeyboardRuleResult {
  const node = getNodeAtPath(doc, selection.path);
  if (!node) return { handled: false, doc, selection };

  const parentPath = selection.path.slice(0, -1);
  const childIdx = selection.path[selection.path.length - 1];
  const siblings = getParentChildren(doc, parentPath);
  if (childIdx === undefined || !siblings) {
    return { handled: false, doc, selection };
  }

  // Rule 1: Backspace inside empty mahoQuoteHeader -> delete header & relocate caret.
  if (node.type === "mahoQuoteHeader") {
    if (node.text.length > 0) {
      return { handled: false, doc, selection };
    }
    const prevTarget = findNearestEditablePath(doc, selection.path, -1, { excludeOwnSignature: true });
    const nextDoc = updateChildrenAtParent(doc, parentPath, (children) =>
      children.filter((_, idx) => idx !== childIdx),
    );
    if (prevTarget) {
      return {
        handled: true,
        doc: nextDoc,
        selection: { kind: "caret", path: prevTarget.path, offset: prevTarget.offset },
      };
    }
    const withParagraph = updateChildrenAtParent(nextDoc, parentPath, (children) => {
      const copy = [...children];
      copy.splice(childIdx, 0, { type: "paragraph", text: "" });
      return copy;
    });
    return {
      handled: true,
      doc: withParagraph,
      selection: { kind: "caret", path: [...parentPath, childIdx], offset: 0 },
    };
  }

  // Rule 2: Backspace on empty line adjacent to mahoQuoteHeader.
  if (node.type === "paragraph" && node.text.length === 0 && selection.offset === 0) {
    const prevSibling = siblings[childIdx - 1];
    const nextSibling = siblings[childIdx + 1];
    if (prevSibling?.type === "mahoQuoteHeader" || nextSibling?.type === "mahoQuoteHeader") {
      const prevEditable = findNearestEditablePath(doc, selection.path, -1);
      const nextDoc = updateChildrenAtParent(doc, parentPath, (children) =>
        children.filter((_, idx) => idx !== childIdx),
      );
      if (prevEditable) {
        return {
          handled: true,
          doc: nextDoc,
          selection: { kind: "caret", path: prevEditable.path, offset: prevEditable.offset },
        };
      }
      return {
        handled: true,
        doc: nextDoc,
        selection: { kind: "caret", path: [...parentPath, Math.max(0, childIdx - 1)], offset: 0 },
      };
    }
  }

  // Rule 3: Backspace at start (offset === 0) of a line inside a quoted blockquote.
  if (selection.offset === 0 && isEnclosingQuotedBlockquote(doc, selection.path)) {
    const isEmpty =
      (node.type === "paragraph" || node.type === "other") && node.text.length === 0;

    if (childIdx === 0) {
      if (isEmpty && siblings.length > 1) {
        const prevEditable = findNearestEditablePath(doc, selection.path, -1);
        const nextDoc = updateChildrenAtParent(doc, parentPath, (children) =>
          children.filter((_, idx) => idx !== 0),
        );
        return {
          handled: true,
          doc: nextDoc,
          selection: prevEditable
            ? { kind: "caret", path: prevEditable.path, offset: prevEditable.offset }
            : { kind: "caret", path: [...parentPath, 0], offset: 0 },
        };
      }
      // First child (non-empty or only child): inert barrier.
      return { handled: true, doc, selection };
    }

    const prevSibling = siblings[childIdx - 1];
    if (!prevSibling) return { handled: true, doc, selection };

    if (prevSibling.type === "mahoQuoteHeader") {
      return { handled: true, doc, selection };
    }

    if (prevSibling.type === "paragraph" && node.type === "paragraph") {
      const joinOffset = prevSibling.text.length;
      const merged: MahoBlockNode = { type: "paragraph", text: prevSibling.text + node.text };
      const nextDoc = updateChildrenAtParent(doc, parentPath, (children) => {
        const copy: MahoBlockNode[] = [];
        for (let i = 0; i < children.length; i++) {
          if (i === childIdx - 1) {
            copy.push(merged);
          } else if (i !== childIdx) {
            const item = children[i];
            if (item) copy.push(item);
          }
        }
        return copy;
      });
      return {
        handled: true,
        doc: nextDoc,
        selection: { kind: "caret", path: [...parentPath, childIdx - 1], offset: joinOffset },
      };
    }

    // Preceded by non-paragraph (nested quote, heading, code block): inert barrier.
    return { handled: true, doc, selection };
  }

  return { handled: false, doc, selection };
}
