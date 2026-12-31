// The supervisor setup control for project memory: per supervised project, whether new agent
// sessions in it are given the decisions the owner taught for it. Off until the owner turns it
// on. Transport-free: the desktop passes IPC actions; anything without them shows nothing.
import { useEffect, useState } from "react";

import { cn } from "../../lib/cn";
import type { ProjectMemoryActions, ProjectMemorySwitch } from "../../lib/projectMemory";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { ErrorNote } from "../ui/ErrorNote";
import { Switch } from "../ui/switch";

import { tr } from "../../mail/app/i18n/language";

export function ProjectMemorySwitches({ actions, className }: { actions: ProjectMemoryActions; className?: string }) {
  const [rows, setRows] = useState<ProjectMemorySwitch[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | null>(null);

  useEffect(() => {
    let live = true;
    actions.list().then(
      (next) => live && setRows(next),
      () => live && setRows([]),
    );
    return () => {
      live = false;
    };
  }, [actions]);

  if (!rows || rows.length === 0) return null;

  const toggle = async (row: ProjectMemorySwitch, enabled: boolean) => {
    if (busy) return;
    setBusy(row.repoIdentity);
    setError(null);
    try {
      setRows(await actions.set(row.repoIdentity, enabled));
    } catch (failure) {
      setError(plainError(failure, tr("Couldn't update project memory.", "프로젝트 메모리 설정을 바꾸지 못했습니다.")));
    } finally {
      setBusy(null);
    }
  };

  return (
    <section data-testid="project-memory-switches" aria-label={tr("Project decisions for agents", "에이전트용 프로젝트 결정 사항")} className={cn("flex min-w-0 flex-col gap-1", className)}>
      <p className="font-medium text-foreground">{tr("Give my project decisions to new agent sessions", "새 에이전트 세션에 내 프로젝트 결정 사항 전달")}</p>
      <p className="text-muted-foreground">{tr("Only what you taught for that project. Off until you turn it on.", "그 프로젝트에서 알려 준 내용만 전달합니다. 직접 켜기 전에는 꺼져 있습니다.")}</p>
      <ul role="list" className="flex min-w-0 flex-col">
        {rows.map((row) => (
          <li key={row.repoIdentity} data-testid={`project-memory-${row.projectId}`} className="flex min-w-0 items-center gap-2 py-1">
            <span className="min-w-0 flex-1 truncate" title={row.repoIdentity}>
              {row.name}
              <span className="text-muted-foreground">
                {" "}
                · {row.items === 1 ? tr("1 decision", "결정 1개") : tr(`${row.items} decisions`, `결정 ${row.items}개`)}
              </span>
            </span>
            <Switch
              aria-label={tr(`Give ${row.name} decisions to agents`, `${row.name} 결정 사항을 에이전트에게 전달`)}
              checked={row.enabled}
              disabled={busy !== null}
              onCheckedChange={(checked) => void toggle(row, checked)}
            />
          </li>
        ))}
      </ul>
      <ErrorNote error={error} data-testid="project-memory-error" className="break-words" />
    </section>
  );
}
