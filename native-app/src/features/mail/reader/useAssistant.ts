import { useEffect, useRef, useState } from "react";

import { useMailStore, type Wire } from "../data";
import { assistantProblem } from "./message";
import { usePorts } from "./ports";
import { readerWords } from "./words";

const say = readerWords.assistant;
export type AssistantWork = "summary" | "draft" | "category";

/** The AI actions of one message. They send it to the AI provider of the settings, so each one waits for a tap. */
export function useAssistant(email: Wire.Email) {
  const { source } = useMailStore();
  const { compose } = usePorts();
  const [working, setWorking] = useState<ReadonlySet<AssistantWork>>(new Set());
  const [summary, setSummary] = useState<string | null>(null);
  const [category, setCategory] = useState<string | null>(null);
  const [problem, setProblem] = useState<{ text: string; settings: boolean } | null>(null);
  // An answer for a message that is closed meanwhile opens nothing.
  const open = useRef(true);
  useEffect(() => {
    open.current = true;
    return () => {
      open.current = false;
    };
  }, []);

  async function run<T>(work: AssistantWork, ask: () => Promise<T>, show: (answer: T) => void | Promise<void>, failed: string): Promise<void> {
    if (working.has(work)) return;
    setWorking((all) => new Set(all).add(work));
    setProblem(null);
    try {
      const answer = await ask();
      if (open.current) await show(answer);
    } catch (error) {
      if (open.current) setProblem(assistantProblem(error, failed));
    } finally {
      if (open.current) setWorking((all) => new Set([...all].filter((other) => other !== work)));
    }
  }

  return {
    working,
    summary,
    category,
    problem,
    summarize: () => run("summary", () => source.call("GetEmailSummary", email.account_id, { email_ids: [email.id] }), (answer) => setSummary(answer.summary), say.summarizeFailed),
    classify: () => run("category", () => source.call("ClassifyEmail", email.account_id, { email_id: email.id }), (answer) => setCategory(answer.category), say.classifyFailed),
    draft:
      compose &&
      (() => run("draft", () => source.call("GetReplyDraft", email.account_id, { email_id: email.id }), ({ draft }) => compose({ kind: "reply", email, all: false, body: draft }), say.draftFailed)),
    dismiss() {
      setProblem(null);
      setCategory(null);
    },
  };
}
