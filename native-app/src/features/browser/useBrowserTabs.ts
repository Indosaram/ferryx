import { useCallback, useEffect, useState } from "react";

import { PROBE_PATH } from "../../connection/wire/routed";
import type { Computer } from "../preview/computer";
import { useHostRequest } from "./host";
import { canOpenBrowserView, type HostRequest, type Tab } from "./reference";

/** A worktree whose tabs are listed; without one, all tabs of the computer. */
export type BrowserPlace = Readonly<{ workspaceId?: string; worktreeSlug?: string }>;

export type BrowserTabs = Readonly<{
  /** Null until the computer answered for the first time. */
  tabs: readonly Tab[] | null;
  capabilities: readonly string[];
  failed: boolean;
  /** Whether a screen should offer the browser at all. */
  offered: boolean;
  reload: () => void;
  add: (tab: Tab) => void;
  remove: (browserId: string) => void;
}>;

const isTab = (value: unknown): value is Tab =>
  typeof value === "object" && value !== null && "browserId" in value && typeof value.browserId === "string";

async function listTabs(request: HostRequest, { workspaceId, worktreeSlug }: BrowserPlace): Promise<Tab[]> {
  const query = [["workspaceId", workspaceId], ["worktreeSlug", worktreeSlug]].flatMap(([name, value]) => (value ? [`${name}=${encodeURIComponent(value)}`] : []));
  const answer = await request(`/api/v1/browser/sessions${query.length > 0 ? `?${query.join("&")}` : ""}`);
  // A computer without the browser has no such list.
  if (answer.status === 404) return [];
  const body = answer.ok ? await answer.json() : null;
  if (!Array.isArray(body)) throw new Error(`the browser tabs were not listed (HTTP ${answer.status})`);
  return body.filter(isTab);
}

async function readCapabilities(request: HostRequest): Promise<string[]> {
  const answer = await request(PROBE_PATH);
  const body = answer.ok ? await answer.json() : null;
  if (typeof body !== "object" || body === null || !("capabilities" in body) || !Array.isArray(body.capabilities)) return [];
  return body.capabilities.filter((name): name is string => typeof name === "string");
}

/** The browser tabs of a computer. Other screens use `offered` to decide whether to show a way in. */
export function useBrowserTabs(computer: Computer, { workspaceId, worktreeSlug }: BrowserPlace = {}): BrowserTabs {
  const { live } = computer;
  const request = useHostRequest(computer);
  const [attempt, setAttempt] = useState(0);
  const [tabs, setTabs] = useState<readonly Tab[] | null>(null);
  const [capabilities, setCapabilities] = useState<readonly string[]>([]);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    if (!live) return;
    let current = true;
    Promise.all([listTabs(request, { workspaceId, worktreeSlug }), readCapabilities(request)]).then(
      ([listed, named]) => {
        if (!current) return;
        setTabs(listed);
        setCapabilities(named);
        setFailed(false);
      },
      (error: unknown) => {
        if (!current) return;
        console.warn("the browser tabs could not be read", error);
        setFailed(true);
        setTabs((known) => known ?? []);
      },
    );
    return () => {
      current = false;
    };
  }, [live, request, workspaceId, worktreeSlug, attempt]);

  return {
    tabs,
    capabilities,
    failed,
    offered: canOpenBrowserView(live !== null, tabs?.length ?? 0, capabilities),
    reload: useCallback(() => setAttempt((count) => count + 1), []),
    add: useCallback((tab: Tab) => setTabs((known) => [...(known ?? []).filter(({ browserId }) => browserId !== tab.browserId), tab]), []),
    remove: useCallback((gone: string) => setTabs((known) => (known ?? []).filter(({ browserId }) => browserId !== gone)), []),
  };
}
