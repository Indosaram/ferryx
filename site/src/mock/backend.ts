import type { BrowserSessionSummary, BrowserState, DirtyState, Worktree, TerminalLifecyclePayload } from '@ui/lib/types';
import { mailCall } from '../demo/mail';
import { setLocalSplitPersistence } from '@ui/lib/localSplitLifecycle';

// The demo preview has no desktop daemon; register a no-op durable binding persistence handler
// so NativeTerminalPane's attach flow can complete registration without throwing missingDurablePersistence.
setLocalSplitPersistence(async () => {});

import type { BookmarkTree } from '@ui/lib/browserLibrary';
import type { NativeMenuCommand, NativeMenuEntry, NativeMenuPoint } from '@ui/lib/contextMenu';
import type { HostResourceSnapshot, ProcessListSnapshot } from '@ui/lib/systemResources';

type Listener = (payload: unknown) => void;
const listeners = new Map<string, Set<Listener>>();
export function on(event: string, handler: Listener) { if (!listeners.has(event)) listeners.set(event, new Set()); listeners.get(event)!.add(handler); return () => { listeners.get(event)?.delete(handler); }; }
export function emitEvent(event: string, payload: unknown) { listeners.get(event)?.forEach((handler) => handler(payload)); }

const worktrees: Worktree[] = [
  { path: '.', head: '6794d53', branch: 'main', bare: false, detached: false, locked: null, prunable: null },
  { path: '../website-login', head: 'a4e91c2', branch: 'fix-login', identity: { wsId: 'website', slug: 'fix-login' }, bare: false, detached: false, locked: null, prunable: null },
  { path: '../website-dark', head: 'f31c08b', branch: 'dark-theme', identity: { wsId: 'website', slug: 'dark-theme' }, bare: false, detached: false, locked: null, prunable: null },
];
/** The agent's dev server does not exist here; its page is a file on this site. */
export const PRICING_PAGE = `${import.meta.env.BASE_URL.replace(/\/$/, '')}/demo/pricing/`;
export const DEMO_BROWSER_URL = 'http://localhost:3000/pricing';
/** Every address shows the pricing page; asking for another one says so. */
function pageUrl(url: string | null | undefined) {
  if (url && url !== 'about:blank' && !url.startsWith('http://localhost:3000')) emitEvent('demo_other_site', url);
  return DEMO_BROWSER_URL;
}
let rdHost = { running: false, enabled: false, allowInput: true, allowClipboard: true, sessions: [], pending: [], error: null };
const bookmarks: BookmarkTree = { version: 1, folders: [], bookmarks: [] };
const GiB = 1024 ** 3, MiB = 1024 ** 2;
const processes: ProcessListSnapshot['processes'] = [
  { pid: 4120, parentPid: 1, name: 'claude', startedAt: 1, cpuPercent: 6.4, residentBytes: 318 * MiB },
  { pid: 4188, parentPid: 4120, name: 'bun', startedAt: 2, cpuPercent: 11.2, residentBytes: 204 * MiB },
  { pid: 4302, parentPid: 1, name: 'claude', startedAt: 3, cpuPercent: 0.8, residentBytes: 291 * MiB },
];
// Loaded on use: it imports the app's modules, which import this one.
const remoteComputer = async () => (await import('../demo/remoteDesktop')).remoteComputer;
let samples = 0;
const resources = (): HostResourceSnapshot => {
  const cpuUtilization = 0.22 + 0.06 * Math.sin(++samples / 2);
  return {
    sampledAtMs: Date.now(), platform: 'macos', cpuCount: 10, cpuUtilization, loadAverage1m: cpuUtilization * 11, memoryTotalBytes: 16 * GiB, memoryUsedBytes: 9.4 * GiB,
    swapTotalBytes: 4 * GiB, swapUsedBytes: 0.3 * GiB, uptimeSeconds: 93_600, diskTotalBytes: 460 * GiB, diskFreeBytes: 281 * GiB, processCount: 512, unavailable: [],
    sessions: [...sessions].map(([sessionId, s], i) => ({ sessionId, pid: 4120 + i * 91, worktreePath: s.cwd, cpuPercent: i ? 0.8 : 17.6, residentBytes: (i ? 291 : 522) * MiB, processCount: i ? 1 : 2 })),
  };
};
async function showMenu(command: string, items: NativeMenuEntry[], position: NativeMenuPoint) {
  const { openContextMenu } = await import('@ui/lib/contextMenu');
  await new Promise<void>((resolve) => void openContextMenu(command as NativeMenuCommand, items, position, (itemId) => { emitEvent('ferryx://menu-action', { id: itemId }); resolve(); }, { preferDom: true, onDismiss: resolve }));
}
const sessions = new Map<string, { cwd: string }>();
const browsers = new Map<string, BrowserState>();
let nextId = 1;
const id = (prefix: string) => `${prefix}-${nextId++}`;
const argsOf = (args: unknown) => (args && typeof args === 'object' ? args as Record<string, any> : {});

export async function invoke(command: string, rawArgs?: unknown): Promise<unknown> {
  const a = argsOf(rawArgs); const request = argsOf(a.request);
  switch (command) {
    case 'cmd_project_register': return { workspaceId: request.workspaceId, repoRoot: request.repoPath };
    case 'cmd_project_refs': return { branches: worktrees.map((w, i) => ({ name: w.branch ?? 'main', isCurrent: i === 0 })), tags: [] };
    case 'cmd_worktree_list': return [...worktrees];
    case 'cmd_worktree_status': {
      const result: DirtyState = { isDirty: false, files: [] };
      return result;
    }
    case 'cmd_worktree_create': {
      const slug = String(request.worktree?.slug ?? 'new-worktree');
      const worktree: Worktree = { ...worktrees[0], path: `../website-${slug}`, branch: slug, identity: { wsId: 'website', slug } };
      worktrees.push(worktree);
      return worktree;
    }
    case 'cmd_worktree_delete': case 'cmd_worktree_delete_destructive': {
      const index = worktrees.findIndex((w) => w.identity?.slug === request.worktree?.slug);
      if (index > 0) worktrees.splice(index, 1);
      return undefined;
    }
    case 'cmd_worktree_resize': return undefined;
    case 'cmd_worktree_delete_preview': return { branch: request.worktree?.slug, head: 'd4e5f6a', upstream: null, merged: false, ahead: 0, behind: 0 };
    case 'cmd_terminal_spawn': {
      const sessionId = id('terminal');
      const s = { cwd: request.cwd || '.' };
      sessions.set(sessionId, s);
      emitEvent('terminal_lifecycle', { sessionId, state: 'started', exitCode: null, reason: null } satisfies TerminalLifecyclePayload);
      return {
        sessionId,
        daemonEpoch: 'demo-epoch',
        session: {
          sessionId,
          workspaceId: request.workspaceId ?? 'website',
          worktree: null,
          cwd: s.cwd,
          cols: 80,
          rows: 24,
          running: true,
          incarnation: null,
        },
      };
    }
    case 'cmd_terminal_list': return [...sessions].map(([sessionId, s]) => ({ sessionId, worktreePath: s.cwd }));
    // The terminal view is drawn by DemoTerminal, so nothing reads or writes a PTY here.
    case 'cmd_terminal_output_channel': case 'cmd_terminal_output_listen': case 'cmd_terminal_write': return undefined;
    case 'cmd_terminal_get_cwd': { const s = sessions.get(a.sessionId); return { cwd: s?.cwd ?? '.' }; }
    case 'cmd_terminal_resize': case 'cmd_terminal_signal': return undefined;
    case 'cmd_terminal_close': sessions.delete(a.sessionId); return undefined;
    case 'cmd_terminal_preferences': return { fontFamily: 'monospace', fontSize: 13, macosOptionAsAlt: false, cursorStyle: 'block', theme: {}, source: 'defaults', status: 'absent', sourcePath: null };
    // The web demo has no libghostty compositor; acknowledge the surface commands so
    // NativeTerminalPane does not surface an attach failure over the preview.
    case 'cmd_native_terminal_attach_viewer':
      return { sessionId: a.sessionId, viewer: false, attachTuple: null };
    case 'cmd_native_terminal_attach':
      return {
        sessionId: a.sessionId,
        attachTuple: a.attachTuple ?? null,
        presented: true,
      };
    case 'cmd_native_terminal_set_focus': case 'cmd_native_terminal_set_bounds': return { cursorCol: 0, cursorRow: 0, cellWidthPx: 8, cellHeightPx: 17 };
    case 'cmd_native_terminal_detach': case 'cmd_native_terminal_send_input': case 'cmd_native_terminal_scroll': case 'cmd_native_terminal_set_preedit': case 'cmd_native_terminal_set_scrollbar_overlay': case 'cmd_native_terminal_set_attention_frame': return undefined;
    case 'cmd_native_terminal_scrollbar': return { total: 0, offset: 0, len: 0 };
    case 'cmd_native_qa_enabled': return false;
    case 'cmd_native_terminal_copy_selection': return null;
    case 'cmd_browser_create': { const browserId = id('browser'); const b: BrowserState = { browserId, webviewLabel: browserId, workspaceId: request.workspaceId, worktreePath: request.worktreePath, profileId: request.profile ?? 'default', generation: 0, url: pageUrl(request.url), title: 'Pricing', loading: false, canGoBack: false, canGoForward: false, zoomFactor: 1, loadError: null, visible: request.visible ?? true }; browsers.set(browserId, b); return b; }
    case 'cmd_browser_navigate': { const b = browsers.get(a.browserId); if (b) { b.url = pageUrl(a.url); b.generation++; } return undefined; }
    case 'cmd_browser_reload': { const b = browsers.get(a.browserId); if (b) b.generation++; emitEvent('demo_reload', a.browserId); return undefined; }
    case 'cmd_browser_get_state': return browsers.get(a.browserId);
    case 'cmd_browser_list': return [...browsers.values()].map((b): BrowserSessionSummary => ({ browserId: b.browserId, webviewLabel: b.webviewLabel, workspaceId: b.workspaceId, url: b.url, title: b.title, visible: b.visible, profileId: b.profileId }));
    case 'cmd_browser_set_bounds': return undefined;
    case 'cmd_browser_set_visible': { const b = browsers.get(a.browserId); if (b) b.visible = a.visible; return undefined; }
    case 'cmd_browser_set_zoom': { const b = browsers.get(a.browserId); if (b) b.zoomFactor = a.zoomFactor; return a.zoomFactor; }
    case 'cmd_browser_vault_matches': return [];
    case 'cmd_browser_focus': return undefined;
    case 'cmd_browser_focus_app': return undefined;
    case 'cmd_browser_close': browsers.delete(a.browserId); return undefined;
    case 'cmd_browser_open_external': window.open(PRICING_PAGE, '_blank', 'noopener'); return undefined;
    case 'cmd_browser_download_list': return [];
    case 'cmd_browser_download_cancel': return false;
    case 'cmd_browser_download_pause': return false;
    case 'cmd_browser_download_to_folder': return { id: 'mock-download', url: a.url, filePath: `/Users/demo/Downloads/${String(a.url).split('/').pop() || 'download'}`, status: 'completed', receivedBytes: 0, createdAtMs: Date.now(), updatedAtMs: Date.now() };
    case 'cmd_browser_set_download_preferences': return undefined;
    case 'cmd_browser_print': return undefined;
    case 'cmd_browser_save_pdf': return false;
    case 'cmd_browser_zoom_step': { const b = browsers.get(a.browserId); if (!b) return 1; const steps = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 3, 5]; const i = steps.findIndex((s) => s >= b.zoomFactor - 0.001); b.zoomFactor = a.direction === 'reset' ? 1 : steps[Math.max(0, Math.min(steps.length - 1, (i < 0 ? steps.length - 1 : i) + (a.direction === 'in' ? 1 : -1)))]; return b.zoomFactor; }
    // Site permissions: the demo page never asks for camera, microphone or location.
    case 'cmd_browser_permission_pending': return [];
    case 'cmd_browser_media_capture': return { browserId: a.browserId, origin: null, camera: false, microphone: false, screen: false };
    case 'cmd_browser_site_permissions_list': return [];
    case 'cmd_browser_permission_decide': case 'cmd_browser_site_permission_revoke': return false;
    case 'cmd_remote_status': return { enabled: false, mode: 'off', port: 43821, boundAddress: null, localIp: null, tailscale: { installed: false, running: false, tailnetName: null, selfDns: null, serveActive: false } };
    case 'cmd_remote_enable': case 'cmd_remote_disable': return invoke('cmd_remote_status');
    case 'cmd_remote_pairing_create': return { code: '482 913', expiresInSeconds: 300 };
    case 'cmd_remote_devices': return []; case 'cmd_remote_device_revoke': return false;
    case 'cmd_tailscale_status': return { installed: false, running: false, tailnetName: null, selfDns: null, serveActive: false };
    case 'cmd_mail_call': return mailCall(a.method, a.args ?? []);
    case 'cmd_mail_status': return { configured: true, opened: true };
    case 'cmd_mail_watch': case 'cmd_mail_watch_passive': return true;
    case 'cmd_rd_supported': return true;
    case 'cmd_rd_connect': return (await remoteComputer()).connect(a.frames);
    case 'cmd_rd_disconnect': return (await remoteComputer()).disconnect();
    case 'cmd_rd_input': return (await remoteComputer()).input(a.events);
    case 'cmd_rd_request_keyframe': return (await remoteComputer()).refresh();
    case 'cmd_rd_surface_attach': return { backend: 'canvas2d', reason: null };
    case 'cmd_rd_list_audio_devices': case 'cmd_ssh_hosts_list': case 'cmd_ssh_list_hosts': return [];
    case 'cmd_rd_host_state': return rdHost;
    case 'cmd_rd_host_set': return (rdHost = { ...rdHost, running: a.enabled, enabled: a.enabled, allowInput: a.allowInput, allowClipboard: a.allowClipboard });
    case 'cmd_browser_bookmarks_get': return { tree: bookmarks, recovery: null };
    case 'cmd_browser_bookmark_add': {
      const bookmark = { id: id('bookmark'), title: a.title, url: a.url, parentId: a.parentId ?? 'bar', position: bookmarks.bookmarks.length, createdAt: Date.now() };
      bookmarks.bookmarks = [...bookmarks.bookmarks, bookmark];
      emitEvent('browser_library_changed', { kind: 'bookmarks' });
      return bookmark;
    }
    case 'cmd_browser_bookmark_delete':
      bookmarks.bookmarks = bookmarks.bookmarks.filter((bookmark) => bookmark.id !== a.id);
      emitEvent('browser_library_changed', { kind: 'bookmarks' });
      return { tree: bookmarks, recovery: null };
    case 'cmd_browser_history_list': case 'cmd_browser_history_suggest': case 'cmd_browser_extensions_list': return [];
    case 'cmd_system_resources': return resources();
    case 'paired_host_operation':
      if (request.operation?.kind !== 'resources') throw { code: 'PAIRED_HOST_CAPABILITY_UNAVAILABLE', message: 'Not available on this page.' };
      return { hostId: request.hostId, result: { kind: 'resources', data: { ...resources(), platform: 'windows', cpuCount: 16, memoryTotalBytes: 32 * GiB, memoryUsedBytes: 12.1 * GiB, sessions: [] } } };
    case 'cmd_system_processes': return { sampledAtMs: Date.now(), platform: 'macos', totalCount: processes.length, truncated: false, processes, unavailable: [] };
    default:
      // Menus the desktop app opens natively are drawn by the page instead.
      if (Array.isArray(a.items) && a.position) return showMenu(command, a.items, a.position);
      // Settings sections and other read-only probes take null as "nothing configured".
      return null;
  }
}
