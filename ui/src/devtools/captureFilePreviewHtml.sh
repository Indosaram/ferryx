#!/usr/bin/env bash
# Real-surface capture for the HTML file preview with agent-browser.
set -uo pipefail

EVIDENCE_DIR="${1:?usage: captureFilePreviewHtml.sh <evidenceDir> <label> [baseUrl]}"
LABEL="${2:-capture}"
BASE_URL="${3:-http://127.0.0.1:5173}"
URL="$BASE_URL/file-open-qa.html"

mkdir -p "$EVIDENCE_DIR"
LOG="$EVIDENCE_DIR/$LABEL-log.txt"
: >"$LOG"

say() { printf '%s\n' "$1" | tee -a "$LOG"; }

PROBE_JS='(() => {
  const frame = document.querySelector("[data-testid=\"file-preview-html-frame\"]");
  const sourceRows = document.querySelectorAll("[data-testid^=\"file-preview-html-line-\"]");
  const toggle = document.querySelector("[data-testid=\"file-preview-html-source-toggle\"]");
  let inner = null;
  try {
    const doc = frame && frame.contentDocument;
    inner = doc
      ? {
          title: doc.title || null,
          heading: doc.querySelector("h1") ? doc.querySelector("h1").textContent : null,
          stamp: doc.getElementById("stamp") ? doc.getElementById("stamp").textContent : null,
          sameOriginAccess: true,
        }
      : null;
  } catch (error) {
    inner = { sameOriginAccess: false, error: String(error).slice(0, 120) };
  }
  return JSON.stringify({
    framePresent: Boolean(frame),
    sandbox: frame ? frame.getAttribute("sandbox") : null,
    srcdocLength: frame ? (frame.getAttribute("srcdoc") || "").length : 0,
    togglePresent: Boolean(toggle),
    togglePressed: toggle ? toggle.getAttribute("aria-pressed") : null,
    sourceRowCount: sourceRows.length,
    inner,
  });
})()'

agent-browser open "$URL" >>"$LOG" 2>&1
agent-browser wait '[data-testid="qa-open-html"]' >>"$LOG" 2>&1
say "loaded $URL"

# agent-browser wraps page output in nonce delimiter lines; keep only the payload between them.
browser_eval() {
    agent-browser eval "$1" 2>>"$LOG" \
        | sed -n '/^--- AGENT_BROWSER_PAGE_CONTENT/,/^--- END_AGENT_BROWSER_PAGE_CONTENT/p' \
        | sed '1d;$d'
}

agent-browser click '[data-testid="qa-open-html"]' >>"$LOG" 2>&1
agent-browser wait '[data-testid="file-preview-html-frame"]' >>"$LOG" 2>&1
agent-browser screenshot "$EVIDENCE_DIR/$LABEL-rendered.png" >>"$LOG" 2>&1
say "rendered: $(browser_eval "$PROBE_JS")"

agent-browser click '[data-testid="file-preview-html-source-toggle"]' >>"$LOG" 2>&1
agent-browser wait '[data-testid="file-preview-html-source"]' >>"$LOG" 2>&1
agent-browser screenshot "$EVIDENCE_DIR/$LABEL-source.png" >>"$LOG" 2>&1
say "source: $(browser_eval "$PROBE_JS")"

agent-browser click '[data-testid="file-preview-html-source-toggle"]' >>"$LOG" 2>&1
agent-browser wait '[data-testid="file-preview-html-frame"]' >>"$LOG" 2>&1
say "back to rendered: $(browser_eval "$PROBE_JS")"

say "evidence: $EVIDENCE_DIR/$LABEL-rendered.png $EVIDENCE_DIR/$LABEL-source.png"
