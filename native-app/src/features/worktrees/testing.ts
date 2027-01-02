// A computer with worktrees and sessions for tests. It answers as the daemon does; a test changes
// what it has, says events, or replaces an answer.
import { fakeConnection } from "../../connection/testing/fakes";
import type { LiveConnection, ResponseLike } from "../../connection/types";
import type { ProjectNode, WorktreeNode } from "./shared";

export const answer = (body: unknown, status = 200): ResponseLike => ({ status, headers: {}, body: new TextEncoder().encode(JSON.stringify(body)) });
export const refusal = (code: string, status = 409, details?: object): ResponseLike => answer({ error: { code, message: code, details } }, status);

/** `slug` null is the project folder itself. */
export function worktree(project: string, slug: string | null, more: Partial<WorktreeNode> = {}): WorktreeNode {
  const path = slug === null ? `/code/${project}` : `/code/${project}/.ferryx-worktrees/${project}/${slug}`;
  return {
    key: `${project}:${path}`,
    workspaceId: project,
    path,
    worktreeSlug: slug,
    lifecycleKey: slug === null ? `p:${project}/${path}` : `w:${project}/${slug}`,
    lifecycle: "active",
    lifecycleRevision: 1,
    label: slug ?? "main",
    branch: slug === null ? "main" : `ferryx/${project}/${slug}`,
    hostLabel: null,
    stale: false,
    listingFailure: null,
    ...(slug === null ? { root: true } : {}),
    ...more,
  };
}

export function project(name: string, slugs: readonly (string | WorktreeNode)[], more: Partial<ProjectNode> = {}): ProjectNode {
  return {
    groupId: `group-${name}`,
    label: name,
    filterLabels: [name],
    hostLabel: null,
    members: [{ workspaceId: name, kind: "local", machineId: null }],
    primaryWorkspaceId: name,
    worktrees: [worktree(name, null), ...slugs.map((slug) => (typeof slug === "string" ? worktree(name, slug) : slug))],
    worktreesEmptyHint: null,
    ...more,
  };
}

export type SessionRow = { sessionId: string; workspaceId: string; running: boolean } & Record<string, unknown>;
export const session = (sessionId: string, workspaceId: string, slug: string | null, more: Record<string, unknown> = {}): SessionRow => ({
  sessionId,
  workspaceId,
  daemonEpoch: "7",
  running: true,
  worktree: slug === null ? null : { wsId: workspaceId, slug },
  cwd: worktree(workspaceId, slug).path,
  ...more,
});

export const sidebar = (projects: readonly ProjectNode[]) => ({
  live: true,
  model: {
    schemaVersion: 1, revision: 1, generatedAt: "2027-01-01T00:00:00Z", source: "desktop", collapsedGroupIds: [], advancedFeatures: false,
    emptyState: projects.length === 0 ? "noProjects" : null, projects: projects.map((entry) => ({ status: null, ...entry })),
  },
});

export const CAPABILITIES = ["worktreeLaneActionsV1", "agentStateResetV1", "sessionAgentLaunchV1", "externalWorktreeSpawnV1", "workspaceViewV1", "paneContinuityV1"];

type Route = (body: unknown) => ResponseLike | Promise<ResponseLike>;

export function worktreeComputer({ projects = [], sessions = [], routes = {}, capabilities = [] }: { projects?: ProjectNode[]; sessions?: SessionRow[]; routes?: Record<string, Route>; capabilities?: string[] } = {}) {
  const fake = fakeConnection();
  const asked: { method: string; path: string; body: unknown }[] = [];
  const has = { projects, sessions, attention: [] as object[], capabilities: [...CAPABILITIES, ...capabilities], routes };
  const own: Record<string, Route> = {
    "GET /api/v1/workspace/sidebar": () => answer(sidebar(has.projects)),
    "GET /api/v1/sessions": () => answer({ completeness: "complete", sessions: has.sessions }),
    "GET /api/v1/workspace/state": () => answer({ activeContext: {}, sessionAttention: has.attention }),
    "GET /api/v1/capabilities": () => answer({ capabilities: has.capabilities }),
  };
  const connection: LiveConnection = Object.assign(fake.connection, {
    probe: async () => "alive" as const,
    async fetch(path: string, { method = "GET", body }: { method?: string; body?: unknown } = {}) {
      const route = `${method} ${path}`;
      const sent: unknown = typeof body === "string" ? JSON.parse(body) : undefined;
      asked.push({ method, path, body: sent });
      return (await (has.routes[route] ?? own[route])?.(sent)) ?? refusal("NOT_FOUND", 404);
    },
  });
  const events = () => fake.sockets.filter(({ path, readyState }) => path === "/api/v1/events" && readyState === 1);
  return {
    connection,
    has,
    asked,
    /** How often a path was asked for. */
    count: (path: string, method = "GET") => asked.filter((one) => one.path === path && one.method === method).length,
    drop: fake.drop,
    refuseSockets: fake.refuseSockets,
    say(event: object) {
      for (const socket of events()) socket.say(event);
    },
    /** What the daemon sends first on every event stream. */
    subscribed(reason = "subscribe") {
      this.say({ type: "inventoryInvalidated", reason, sequence: "1", payload: { completeness: "complete", sessions: { completeness: "complete", sessions: has.sessions } } });
    },
  };
}
