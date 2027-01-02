import { useEffect, useMemo, useState } from "react";

import type { Clock } from "../../../connection/types";
import { placesOf, titlesOf } from "../../worktrees/places";
import { useFleetState } from "../../worktrees/WorktreesProvider";
import type { ChatLane, TranscriptFacts } from "../transcript/contract";
import { type ChipItem, REFERENCE_WORKSPACE_FILES_V1 } from "./shared";
import { commandsOf, filesOf, matching, type Suggestion, wantedAt } from "./suggestions";
import { read } from "./wire";

const PAUSE_MS = 150;
const NONE: readonly Suggestion[] = [];

/** The sessions and pull requests of the chat's computer. */
function useNamed(machine: string, sessionId: string): { readonly threads: readonly ChipItem[]; readonly pulls: readonly ChipItem[] } {
  const { sections } = useFleetState();
  const section = sections.find(({ key }) => key === machine);
  return useMemo(() => {
    const places = section ? [...placesOf(section).values()] : [];
    return {
      threads: places.flatMap((place) => place.sessions.filter((session) => session.agentType && session.sessionId !== sessionId).map((session): ChipItem => ({ id: session.sessionId, kind: "thread", label: titlesOf(place).get(session.sessionId) ?? place.label, detail: place.label }))),
      pulls: places.flatMap(({ node: { pullRequest }, label }): ChipItem[] => (pullRequest ? [{ id: pullRequest.url, kind: "pr", label: `#${pullRequest.prNumber}`, detail: `${pullRequest.repo} ${label}` }] : [])),
    };
  }, [section, sessionId]);
}

/** What fits the word at the cursor. Null while nothing can be completed there. */
export function useSuggestions(lane: ChatLane, current: () => ChatLane, { composer }: TranscriptFacts, clock: Clock, text: string, caret: number) {
  const wanted = useMemo(() => wantedAt(text, caret), [text, caret]);
  const { threads, pulls } = useNamed(lane.machine, lane.session.sessionId);
  const [files, setFiles] = useState<{ query: string; items: readonly Suggestion[] } | null>(null);
  const query = wanted?.kind === "file" && lane.capabilities.includes(REFERENCE_WORKSPACE_FILES_V1) ? wanted.query : null;
  useEffect(() => {
    if (query === null) return setFiles(null);
    let over = false;
    const cancel = clock.after(PAUSE_MS, () => void read(current(), "workspace-files", { q: query, limit: "40" }).then((answer) => {
      if (!over) setFiles({ query, items: filesOf(answer) });
    }));
    return () => {
      over = true;
      cancel();
    };
  }, [query, clock, current]);
  return useMemo(() => {
    if (!wanted) return null;
    const items = {
      command: () => commandsOf(composer, wanted.query),
      thread: () => matching(threads, wanted.query),
      pr: () => matching(pulls, wanted.query),
      // The last files stay until the next ones are there.
      file: () => files?.items ?? NONE,
    }[wanted.kind]();
    // Most words with these signs are just text.
    if (items.length === 0) return null;
    const chipOf = (id: string) => (wanted.kind === "thread" ? threads : wanted.kind === "pr" ? pulls : []).find((item) => item.id === id) ?? null;
    return { wanted, items, chipOf };
  }, [wanted, composer, threads, pulls, files]);
}
