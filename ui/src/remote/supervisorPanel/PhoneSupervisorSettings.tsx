// The desktop's project-decision switches and automations on the phone: the same components, fed
// by the panel host's owner routes (`supervisor/project-memory`, `supervisor/cron`) over the
// authenticated supervisor fetch. A machine without them says so instead of drawing nothing.
import { useEffect, useMemo, useState } from "react";

import { AutomationsPanel } from "../../components/automations/AutomationsPanel";
import { createCronClient, type CronClient, type HubCronIpcReply } from "../../components/automations/cronClient";
import { ProjectMemorySwitches } from "../../components/supervisor/ProjectMemorySwitches";
import { parseProjectMemory, type ProjectMemoryActions } from "../../lib/projectMemory";
import { SupervisorReconnecting } from "../../components/supervisorPanel/SupervisorReconnecting";
import { useReconnectRetry } from "../../lib/supervisorConnection";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remoteSupervisor";

import { tr } from "../../mail/app/i18n/language";
export const SUPERVISOR_SETTINGS_CAPABILITY = "supervisorSettingsV1";

const PROJECT_MEMORY_PATH = "/api/v1/supervisor/project-memory";
const CRON_PATH = "/api/v1/supervisor/cron";

type Access = "checking" | "ready" | "viewOnly" | "unsupported" | "offline";

const UNAVAILABLE_COPY: Record<Exclude<Access, "checking" | "ready" | "offline">, string> = {
  get viewOnly() { return tr("This device can only view that computer. Automations and project decisions need control access.", "이 기기는 그 컴퓨터를 보기만 할 수 있습니다. 예약 작업과 프로젝트 결정에는 제어 권한이 필요합니다."); },
  get unsupported() { return tr("Update Ferryx on that computer to manage automations and project decisions from here.", "여기서 예약 작업과 프로젝트 결정을 관리하려면 그 컴퓨터의 Ferryx를 업데이트하세요."); },
};

function decode(res: SupervisorHttpResponse): unknown {
  const text = typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body);
  if (!text) return undefined;
  try {
    return JSON.parse(text);
  } catch (error) {
    if (error instanceof SyntaxError) return text;
    throw error;
  }
}

/** A refusal as the `{code, message}` the shared switches show. */
function refusal(res: SupervisorHttpResponse): { code: string; message: string } {
  const body = decode(res) as { error?: { code?: unknown; message?: unknown } } | undefined;
  return {
    code: typeof body?.error?.code === "string" ? body.error.code : "HTTP_ERROR",
    message: typeof body?.error?.message === "string" ? body.error.message : `Request failed (${res.status})`,
  };
}

function postJson(body: unknown) {
  return { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

export function phoneProjectMemoryActions(fetchLike: SupervisorFetch): ProjectMemoryActions {
  const rows = (res: SupervisorHttpResponse) => {
    if (res.status < 200 || res.status >= 300) throw refusal(res);
    return parseProjectMemory(decode(res));
  };
  return {
    list: async () => rows(await fetchLike(PROJECT_MEMORY_PATH)),
    set: async (repoIdentity, enabled) => rows(await fetchLike(PROJECT_MEMORY_PATH, postJson({ repoIdentity, enabled }))),
  };
}

export function phoneCronClient(fetchLike: SupervisorFetch): CronClient {
  return createCronClient(async (method, path, body) => {
    const res = await fetchLike(CRON_PATH, postJson({ method, path, body }));
    // The route wraps the hub's answer as `{status, value}`; its own refusals are the machine envelope.
    if (res.status < 200 || res.status >= 300) return { status: res.status, value: refusal(res) };
    const reply = decode(res) as HubCronIpcReply | undefined;
    if (!reply || typeof reply.status !== "number") throw new Error(`Invalid hub cron response for ${method} ${path}`);
    return reply;
  });
}

type AccessResult = { readonly access: Access; readonly error?: unknown };

async function readAccess(fetchLike: SupervisorFetch): Promise<AccessResult> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchLike("/api/v1/capabilities");
  } catch (error) {
    console.warn("supervisor settings: capabilities unreadable", error);
    return { access: "offline", error };
  }
  if (res.status < 200 || res.status >= 300) {
    const body = decode(res) as { error?: unknown } | undefined;
    return { access: "offline", error: body?.error ?? refusal(res) };
  }
  const document = decode(res) as { permission?: unknown; capabilities?: unknown } | undefined;
  if (document?.permission === "view") return { access: "viewOnly" };
  return {
    access: Array.isArray(document?.capabilities) && document.capabilities.includes(SUPERVISOR_SETTINGS_CAPABILITY)
      ? "ready"
      : "unsupported",
  };
}

/** 44px touch targets on the shared desktop-density controls. */
const TOUCH_TARGETS =
  "[&_button:not([role=switch])]:min-h-11 [&_input]:min-h-11 [&_li]:min-h-11 [&_[role=switch]]:relative [&_[role=switch]]:after:absolute [&_[role=switch]]:after:-inset-3";

export function PhoneSupervisorSettings({ fetchLike }: { readonly fetchLike: SupervisorFetch }) {
  const [accessState, setAccessState] = useState<AccessResult>({ access: "checking" });
  const { access, error: offlineError } = accessState;
  const projectMemory = useMemo(() => phoneProjectMemoryActions(fetchLike), [fetchLike]);
  const cron = useMemo(() => phoneCronClient(fetchLike), [fetchLike]);

  useEffect(() => {
    let live = true;
    setAccessState({ access: "checking" });
    void readAccess(fetchLike).then((next) => live && setAccessState(next));
    return () => {
      live = false;
    };
  }, [fetchLike]);

  useReconnectRetry(access === "offline", () => readAccess(fetchLike).then(setAccessState));

  if (access === "checking") return null;
  if (access === "offline") return <SupervisorReconnecting className="px-1 text-sm" error={offlineError} onOpenMachines={null} />;
  if (access !== "ready") {
    return (
      <p role="status" data-testid="phone-supervisor-settings-unavailable" className="px-1 text-sm text-muted-foreground">
        {UNAVAILABLE_COPY[access]}
      </p>
    );
  }
  return (
    <div data-testid="phone-supervisor-settings" className={`flex min-w-0 flex-col gap-5 text-sm ${TOUCH_TARGETS}`}>
      <ProjectMemorySwitches actions={projectMemory} />
      <AutomationsPanel client={cron} />
    </div>
  );
}
