/**
 * Sandbox attribute shared by read-only HTML previews (`FilePreviewHtml`).
 * Scripts may run inside the page, but without `allow-same-origin` the frame
 * stays in an opaque origin with no access to the app's session data or IPC.
 */
export const HTML_RENDER_SANDBOX = "allow-scripts";
