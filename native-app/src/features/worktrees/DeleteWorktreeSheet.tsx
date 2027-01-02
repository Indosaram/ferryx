import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, EmptyState, ErrorNote, haptic, Loading, Sheet, space, SwitchRow, Text } from "../../ui";
import { asksTwice, blockerOf, type DeleteTarget, deleteWorktree, type Preview, readPreview } from "./deletion";
import { placeOf } from "./places";
import type { WorktreeParams } from "./screens";
import type { Place } from "./target";
import { restoreWorktree } from "./worktreeActions";
import { useFleetState, useWorktrees } from "./WorktreesProvider";

const isSsh = ({ workspaceId }: DeleteTarget) => workspaceId.startsWith("ssh:");

type Props = NativeStackScreenProps<WorktreeParams, "DeleteWorktree">;

export function DeleteWorktreeSheet({ navigation, route: { params } }: Props) {
  const { sections } = useFleetState();
  // The row can leave the list while the sheet is open; what the person decides about stays.
  const [place] = useState(() => placeOf(sections.find(({ key }) => key === params.machine), params.worktree));
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const mounted = useRef(true);
  useEffect(() => () => { mounted.current = false; }, []);
  const onBusy = useCallback((next: boolean) => {
    busyRef.current = next;
    setBusy(next);
  }, []);
  const onDone = useCallback(() => {
    if (mounted.current) navigation.goBack();
  }, [navigation]);
  useEffect(() => navigation.setOptions({ gestureEnabled: !busy }), [navigation, busy]);
  useEffect(
    () => navigation.addListener("beforeRemove", (event) => {
      if (busyRef.current) event.preventDefault();
    }),
    [navigation],
  );
  const say = strings.worktrees.remove;
  return (
    <Sheet title={say.title} onClose={() => busyRef.current || navigation.goBack()}>
      {place?.node.worktreeSlug ? <Deletion place={place} slug={place.node.worktreeSlug} busy={busy} onBusy={onBusy} onDone={onDone} /> : <EmptyState title={say.refused.WORKTREE_NOT_FOUND} />}
    </Sheet>
  );
}

type DeletionProps = { place: Place; slug: string; busy: boolean; onBusy: (busy: boolean) => void; onDone: () => void };

function Deletion({ place, slug, busy, onBusy, onDone }: DeletionProps) {
  const { fleet, messages } = useWorktrees();
  const { section, node, label } = place;
  const { workspaceId } = node;
  const [target] = useState<DeleteTarget>({ workspaceId, wsId: workspaceId, slug, label });
  const ssh = isSsh(target);
  const retires = !ssh && section.capabilities.includes("worktreeRetireV1");
  const [preview, setPreview] = useState<Preview | null | "reading">("reading");
  const [deleteBranch, setDeleteBranch] = useState(retires);
  const [confirming, setConfirming] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const say = strings.worktrees.remove;
  /** Known at once, where `busy` is known after the next drawing. */
  const running = useRef(false);

  const read = useCallback(async () => {
    setPreview("reading");
    const computer = fleet.computer(section.key);
    setPreview(computer ? await readPreview(computer, target) : null);
  }, [fleet, section.key, target]);
  useEffect(() => void read(), [read]);

  if (preview === "reading") return <Loading label={say.checking} inline />;
  const choice = { deleteBranch: !ssh && deleteBranch && (retires || (preview?.branchMerged ?? true)), confirmed: confirming, retires, sshPanes: section.capabilities.includes("sshWorktreeDeletePanesV1") };
  const blocker = blockerOf(target, preview, retires);

  async function remove(known: Preview | null): Promise<void> {
    if (running.current) return;
    if (!confirming && asksTwice(target, known, choice)) return setConfirming(true);
    const computer = fleet.computer(section.key);
    if (!computer) return setError(say.unreachable(section.name));
    running.current = true;
    onBusy(true);
    setError(null);
    let result: Awaited<ReturnType<typeof deleteWorktree>>;
    try {
      result = await deleteWorktree(computer, section.name, target, known, choice);
    } finally {
      running.current = false;
      onBusy(false);
    }
    if (result.kind === "confirm") return setConfirming(true);
    if (result.kind === "refused") {
      haptic("error");
      setConfirming(false);
      setError(result.message);
      return read();
    }
    haptic("success");
    const { receipt } = result;
    const restore = async () => {
      const current = fleet.computer(section.key);
      messages.say(current && (await restoreWorktree(current, workspaceId, receipt ?? "")) ? say.restored(label) : say.restoreFailed(label));
    };
    messages.say(result.note ?? say.deleted(label), receipt === null ? undefined : { label: say.restore, onPress: () => void restore() });
    onDone();
  }

  const submit = confirming ? (ssh ? say.discard : say.confirmArchive) : asksTwice(target, preview, choice) && !ssh ? say.archive : say.submit;
  return (
    <View testID="delete-worktree" style={styles.body}>
      <Text>{ssh ? say.questionSsh(label) : say.question(label)}</Text>
      <Warnings preview={preview} ssh={ssh} retires={retires} />
      {ssh ? null : (
        <SwitchRow
          testID="delete-branch"
          title={say.branch}
          detail={preview?.branchMerged === false ? (retires ? say.branchArchived : say.branchKept) : undefined}
          on={choice.deleteBranch}
          disabled={busy || (preview?.branchMerged === false && !retires)}
          onChange={setDeleteBranch}
        />
      )}
      {confirming && !ssh ? <Text variant="secondary" color="textSecondary">{say.confirmDetail}</Text> : null}
      {error ? <ErrorNote message={error} /> : null}
      <Button testID="confirm-delete" label={submit} kind="destructive" wide busy={busy} disabled={blocker !== null} onPress={() => void remove(preview)} />
    </View>
  );
}

/** What is in the way, or would be lost. */
function Warnings({ preview, ssh, retires }: { preview: Preview | null; ssh: boolean; retires: boolean }) {
  const say = strings.worktrees.remove;
  if (!preview) return <ErrorNote message={ssh ? say.uncheckedSsh : say.unchecked} />;
  const { dirty, open, supervisorWork } = preview;
  const lines = [
    ...(supervisorWork ? [say.supervisor] : []),
    ...(open.length > 0 ? [`${say.terminals(open.length)} ${ssh ? say.terminalsEnd : say.terminalsBlock}`] : []),
    ...(dirty > 0 ? [`${say.dirty(dirty)} ${ssh ? say.dirtyLost : retires ? say.dirtyKept : say.dirtyBlocks}`] : []),
  ];
  return lines.map((line) => <ErrorNote key={line} message={line} />);
}

const styles = StyleSheet.create({ body: { padding: space.l, gap: space.l } });
