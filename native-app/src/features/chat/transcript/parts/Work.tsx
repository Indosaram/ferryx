import { memo, type ReactNode, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../../../strings";
import { Button, type IconName, space, Text, useTheme } from "../../../../ui";
import { useActions, useChatLook, useFold } from "../context";
import { CodeBlock } from "../markdown/CodeBlock";
import { Markdown } from "../markdown/Markdown";
import { formatWorkedDuration, partExitCode, type PayloadResult, tailLines, type TaskResult, type TaskStatus, type ToolPart } from "../shared";
import { callLine, sharedStatus, type Step, summaryOf, taskLine, toolStatus, workKind } from "../work";
import { Fold, FoldLine } from "./Fold";
import { contains } from "./Marked";

const TAIL = 40;
const ICONS = { commands: "terminal", edits: "edit", tasks: "chat", reads: "document", other: "tools" } as const satisfies Record<ReturnType<typeof workKind>, IconName>;

const say = strings.chat;
export const sizeLabel = (bytes: number): string => (bytes < 1024 ? `${bytes} B` : bytes < 1024 * 1024 ? `${Math.round(bytes / 1024)} KB` : `${(bytes / 1024 / 1024).toFixed(1)} MB`);

function State({ status }: { status: TaskStatus | null }) {
  // What ended well needs no word; its line says what was done.
  if (!status || status === "completed") return null;
  return <Text variant="caption" color={status === "failed" ? "danger" : status === "running" ? "working" : "textSecondary"}>{say.status[status]}</Text>;
}

/** The steps an agent took one after the other. Closed it still shows those that run or failed. */
export const Work = memo(function Work({ id, steps }: { id: string; steps: readonly Step[] }) {
  const [only] = steps;
  const { find } = useChatLook();
  if (steps.length === 1 && only) return <StepRow id={`${id}/${only.key}`} step={only} />;
  const all = steps.map((step) => <StepRow key={step.key} id={`${id}/${step.key}`} step={step} />);
  const telling = all.filter((_, index) => ["running", "failed"].includes(statusOf(steps[index]!) ?? ""));
  return (
    <WorkGroup id={id} steps={steps} finding={find !== "" && steps.some((step) => holds(step, find))} telling={telling}>
      {all}
    </WorkGroup>
  );
});

function WorkGroup({ id, steps, finding, telling, children }: { id: string; steps: readonly Step[]; finding: boolean; telling: readonly ReactNode[]; children: ReactNode }) {
  const [open, toggle] = useFold(id, finding);
  return (
    <View>
      <FoldLine testID="work-group" title={summaryOf(steps)} trailing={<State status={sharedStatus(steps)} />} open={open} onPress={toggle} />
      <View style={styles.nested}>{open ? children : telling}</View>
    </View>
  );
}

const statusOf = (step: Step): TaskStatus | null => (step.kind === "task" ? step.task.status : toolStatus(step.part));
const holds = (step: Step, find: string): boolean =>
  (step.kind === "task" ? [step.task.title, step.task.result] : [step.part.summary, step.part.input, step.part.output, ...step.tasks.map(({ result }) => result)]).some((text) => contains(text, find));

const StepRow = memo(function StepRow({ id, step }: { id: string; step: Step }) {
  const { find } = useChatLook();
  const finding = find !== "" && holds(step, find);
  if (step.kind === "task") return <TaskRow id={id} task={step.task} finding={finding} />;
  const { part, tasks } = step;
  const { verb, object } = callLine(part);
  const status = toolStatus(part);
  return (
    <View>
      <Fold id={id} testID="tool-row" icon={ICONS[workKind(part.name)]} title={verb} detail={object} trailing={<State status={status} />} automatic={status === "failed" || finding}>
        {() => <ToolBody part={part} />}
      </Fold>
      {tasks.length > 0 ? <View style={styles.nested}>{tasks.map((task) => <TaskRow key={task.id} id={`${id}/${task.id}`} task={task} finding={finding} />)}</View> : null}
    </View>
  );
});

export function ToolBody({ part }: { part: ToolPart }) {
  const { loadOutput } = useActions();
  const [loaded, setLoaded] = useState<{ id: string; result: PayloadResult | null } | null>(null);
  const [whole, setWhole] = useState(false);
  const words = say.tool;
  const running = part.status === "running";
  const ref = part.outputPayload ?? part.outputRef ?? null;
  const size = part.outputPayload?.byteLength ?? part.outputSize ?? null;
  // What was loaded belongs to one output: a call that goes on gets another.
  const id = JSON.stringify(ref);
  const mine = loaded?.id === id ? loaded : null;
  const got = mine?.result ?? null;
  const body = got && "body" in got ? got.body : part.output;
  const tail = running && !whole ? tailLines(body, TAIL) : body;
  const more = ref !== null && !(got && "body" in got) && (part.outputPayload?.truncated !== false || !part.output);
  const code = partExitCode(part);
  const load = async () => {
    setLoaded({ id, result: null });
    const result = await loadOutput!(ref!).catch((): PayloadResult => ({ status: "unavailable", code: "FAILED" }));
    setLoaded((now) => (now?.id === id ? { id, result } : now));
  };
  const cut = got?.status === "truncated" ? words.truncated(sizeLabel(got.cap)) : got?.status === "expired" || got?.status === "notFound" ? words.expired : got?.status === "unavailable" ? words.failed : null;
  return (
    <View style={styles.tool}>
      {part.input.trim() ? <Labelled label={words.input}><CodeBlock code={part.input} language={workKind(part.name) === "commands" ? "bash" : languageOf(part.input)} /></Labelled> : null}
      {tail.trim() ? <Labelled label={tail === body ? words.output : `${words.output}. ${words.tail(TAIL)}`}><CodeBlock code={tail} language={languageOf(tail)} /></Labelled> : null}
      {tail !== body ? <Button kind="plain" label={words.whole(null)} onPress={() => setWhole(true)} /> : null}
      {code !== null ? <Text variant="caption" color={code === 0 ? "textSecondary" : "danger"}>{words.exit(code)}</Text> : null}
      {more && loadOutput && (!cut || got?.status === "unavailable") ? <Button kind="plain" testID="load-output" busy={mine !== null && got === null} label={cut ? strings.chat.retry : part.output ? words.whole(size === null ? null : sizeLabel(size)) : words.load} onPress={() => void load()} /> : null}
      {cut ? <Text variant="caption" color="textSecondary">{cut}</Text> : null}
    </View>
  );
}

const languageOf = (text: string): string | null => (/^\s*[{[]/.test(text) ? "json" : /^(diff --git|--- |@@ )/m.test(text) ? "diff" : null);

function Labelled({ label, children }: { label: string; children: ReactNode }) {
  return (
    <View style={styles.labelled}>
      <Text variant="caption" color="textSecondary">{label}</Text>
      {children}
    </View>
  );
}

function TaskRow({ id, task, finding }: { id: string; task: TaskResult; finding: boolean }) {
  const line = taskLine(task, formatWorkedDuration);
  return (
    <Fold id={id} testID="task-row" icon="chat" title={task.title} trailing={<Text variant="caption" color={task.status === "failed" ? "danger" : task.status === "running" ? "working" : "textSecondary"}>{say.status[task.status]}</Text>} automatic={task.status === "failed" || finding}>
      {() => (
        <View style={styles.tool}>
          {line ? <Text variant="caption" color="textSecondary">{line}</Text> : null}
          {task.result.trim() ? <Markdown text={task.result} quiet /> : <Text variant="secondary" color="textSecondary">{say.task.none}</Text>}
          {task.resultCut ? <Text variant="caption" color="textSecondary">{say.task.cut}</Text> : null}
        </View>
      )}
    </Fold>
  );
}

/** A quiet line down the side of what belongs together. */
export function Aside({ children }: { children: ReactNode }) {
  const { colors } = useTheme();
  return <View style={[styles.aside, { borderLeftColor: colors.border }]}>{children}</View>;
}

const styles = StyleSheet.create({
  nested: { paddingLeft: space.l },
  tool: { gap: space.s },
  labelled: { gap: space.xs },
  aside: { borderLeftWidth: 2, paddingLeft: space.m },
});
