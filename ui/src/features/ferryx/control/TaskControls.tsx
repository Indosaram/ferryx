import { useState } from "react";
import { safeRandomUUID } from "../../../lib/uuid";
import type { TargetRef, JsonValue } from "../../../lib/scopedContracts";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
import { ControlClient } from "./client";
import { Button } from "../../../components/ui/button";
import { ErrorNote } from "../../../components/ui/ErrorNote";
import { Input } from "../../../components/ui/input";
/** Explicit target only. Failed requests keep the same request ID for a safe retry. */
export function TaskControls({client,target,hostId,workspaceId,canControl,onChanged}:{client:ControlClient;target:TargetRef|null;hostId:string;workspaceId:string;canControl:boolean;onChanged:()=>void}) {
  const [busy,setBusy]=useState(false),[error,setError]=useState<PlainError|null>(null),[text,setText]=useState("");
  const [request,setRequest]=useState<{key:string;id:string}|null>(null);
  async function send(operation:"create"|"start"|"prompt"|"stop") {
    const params:JsonValue=operation==="create"?{hostId,workspaceId}:operation==="prompt"?{text}:{};
    const key=JSON.stringify([operation,target,params]);
    const id=request?.key===key?request.id:safeRandomUUID();
    setRequest({key,id});setBusy(true);setError(null);
    try {await client.mutate(operation,id,params,operation==="create"?undefined:target!);setRequest(null);if(operation==="prompt")setText("");onChanged();}
    catch(e){
      const lead = operation === "create"
        ? tr("Couldn't create the task.", "작업을 만들지 못했습니다.")
        : operation === "start"
          ? tr("Couldn't start the agent.", "에이전트를 시작하지 못했습니다.")
          : operation === "stop"
            ? tr("Couldn't stop the agent.", "에이전트를 중지하지 못했습니다.")
            : tr("Couldn't send your message.", "메시지를 보내지 못했습니다.");
      setError(plainError(e, lead));
    }
    finally{setBusy(false);}
  }
  return <section aria-label="Task controls" aria-busy={busy} className="space-y-2">
    {!canControl && <p className="text-xs text-muted-foreground">View-only access</p>}
    {error && <ErrorNote error={error} />}
    <div className="flex flex-wrap gap-2">
      <Button data-testid="task-create" size="sm" disabled={!canControl||busy||!hostId||!workspaceId} onClick={()=>void send("create")}>Create task</Button>
      <Button data-testid="agent-start" variant="outline" size="sm" disabled={!canControl||busy||!target} onClick={()=>void send("start")}>Start agent</Button>
      <Button data-testid="agent-stop" variant="outline" size="sm" disabled={!canControl||busy||!target} onClick={()=>void send("stop")}>Stop agent</Button>
    </div>
    <form className="flex gap-2" onSubmit={e=>{e.preventDefault();if(canControl&&!busy&&target&&text)void send("prompt");}}>
      <Input aria-label="Agent input" value={text} onChange={e=>setText(e.target.value)} disabled={!canControl||busy||!target} />
      <Button type="submit" disabled={!canControl||busy||!target||!text}>Send</Button>
    </form>
  </section>;
}
