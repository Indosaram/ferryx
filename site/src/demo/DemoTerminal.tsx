import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { DemoSession } from "./script";

/** The same session as the chat view, drawn the way Claude Code prints it in a terminal. */
export function DemoTerminal({ session }: { readonly session: DemoSession }) {
  useSyncExternalStore(session.subscribe, session.version);
  const [draft, setDraft] = useState("");
  const log = useRef<HTMLDivElement>(null);
  useEffect(() => { log.current!.scrollTop = log.current!.scrollHeight; });
  return (
    <div className="absolute inset-0 z-10 flex flex-col bg-[#0a0a0a] px-3 pb-2 pt-7 font-mono text-[13px] leading-[1.45] text-[#e5e5e5]">
      <div ref={log} className="min-h-0 flex-1 overflow-y-auto whitespace-pre-wrap">
        {session.turns.map((turn) => turn.parts.map((part, i) => {
          if (part.kind === "tool") return <div key={`${turn.id}${i}`} className="mb-3"><span className="text-[#4ade80]">⏺</span> <b>{part.name}</b>({part.summary}){"\n"}<span className="text-[#a3a3a3]">  ⎿  {part.output.split("\n")[0]}</span></div>;
          if (part.kind !== "text") return null;
          return turn.role === "user"
            ? <div key={`${turn.id}${i}`} className="mb-3 bg-[#262626]">❯ {part.text}</div>
            : <div key={`${turn.id}${i}`} className="mb-3">⏺ {part.text.replace(/\*\*/g, "")}</div>;
        }))}
        {session.working && <div className="text-[#d97757]">✻ Working… <span className="text-[#a3a3a3]">(esc to interrupt)</span></div>}
      </div>
      {session.prompt ? (
        <div className="border-t border-[#404040] pt-2"><b>{session.prompt.title}</b>{"  "}{session.prompt.body}<p className="mt-2">{session.prompt.question}</p>
          {session.prompt.options.map((option, i) => <button key={option.label} type="button" onClick={() => session.answer(i)} className="block w-full text-left hover:text-[#93c5fd]">{i === 0 ? "❯" : " "} {i + 1}. {option.label}</button>)}
        </div>
      ) : (
        <form onSubmit={(event) => { event.preventDefault(); if (draft.trim() && !session.working) { session.submit(draft.trim()); setDraft(""); } }} className="flex border-y border-[#404040] py-1.5">
          <span className="mr-2">❯</span><input value={draft} onChange={(event) => setDraft(event.target.value)} aria-label="Message Claude Code" className="min-w-0 flex-1 bg-transparent outline-none" />
        </form>
      )}
      <p className="pt-1 text-[#a3a3a3]">? for shortcuts</p>
    </div>
  );
}
