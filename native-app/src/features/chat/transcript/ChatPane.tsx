import { useNavigation } from "@react-navigation/native";
import * as Clipboard from "expo-clipboard";
import { type ReactElement, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";
import { KeyboardAvoidingView } from "react-native-keyboard-controller";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { Button, EmptyState, ErrorNote, haptic, Loading, space, Text } from "../../../ui";
import { usePhoneData } from "../../account/AccountProvider";
import { FindBar } from "../../files/FindBar";
import type { FilesParams } from "../../files/screens";
import { openLink } from "../../files/useViewerEvents";
import { useMachine } from "../../machines/MachinesProvider";
import { findSession, titlesOf } from "../../worktrees/places";
import type { WorktreeNavigation } from "../../worktrees/screens";
import type { SessionContentProps } from "../../worktrees/sessionContent";
import { targetOf } from "../../worktrees/target";
import { useWorktrees } from "../../worktrees/WorktreesProvider";
import { ActionsContext, type ChatActions, type ChatLook, LookContext, type MessageText, type Picture } from "./context";
import type { ChatComposer, ChatLane, ComposerHandle, TranscriptFacts, TranscriptHandle } from "./contract";
import { type Entry, textOf } from "./entries";
import { Hero } from "./Hero";
import { jumpTo, takeJump } from "./jumps";
import { documentLink } from "./links";
import { OptionsSheet } from "./OptionsSheet";
import { Divider } from "./parts/RowView";
import { matchesIn, soughtIn } from "./parts/Marked";
import { copyPicture, sharePicture } from "./pictures";
import { PictureViewer } from "./PictureViewer";
import type { HostImage } from "./requests";
import { activityOf, createRowMaker, isRunning, wordsOf } from "./rows";
import { createRowStore } from "./rowStore";
import { HistorySearch } from "./search/HistorySearch";
import { READ_CAPABILITY, SEARCH_CAPABILITY } from "./search/requests";
import { SelectText } from "./SelectText";
import { referenceHistoryDisclosure } from "./shared";
import { Top } from "./Top";
import { type ListHandle, TranscriptList } from "./TranscriptList";
import { useAnnouncer } from "./useAnnouncer";
import { type OpenChat, useChat } from "./useChat";
import { contextTokensOf } from "./work";

const say = strings.chat;
/** Pictures held for the rows that come back. The ones asked for longest ago go first. */
const PICTURES = 24;

type Over = { readonly kind: "options" | "history" } | { readonly kind: "select"; readonly message: MessageText } | { readonly kind: "picture"; readonly picture: Picture };

const sentPrompts = (entries: readonly Entry[]): readonly string[] => [
  ...new Set(entries.flatMap(({ role, source, pending, parts }) => (role === "user" && source !== "runtime" && !pending ? [textOf(parts).trim()] : [])).filter(Boolean).reverse()),
].reverse();

/** The chat of a session. `composer` is what writes in it. */
export function ChatPane({ composer: Composer, ...props }: SessionContentProps & { composer?: ChatComposer }) {
  const { target: shown, session, place, link, computer } = props;
  const [chat, state] = useChat(props);
  const { entries, page, problem } = state;
  const { messages, fleet } = useWorktrees();
  const notify = messages.say;
  const navigation = useNavigation<WorktreeNavigation>();
  const host = useMachine(shown.machine)?.target ?? null;
  const { bottom } = useSafeAreaInsets();
  const list = useRef<ListHandle>(null);
  const composer = useRef<ComposerHandle>(null);
  const visibility = usePhoneData((phone) => phone.preference("toolCallVisibility"));
  const drawsMath = usePhoneData((phone) => phone.preference("renderMath"));
  const level = usePhoneData((phone) => phone.preference("announceLevel"));
  const [over, setOver] = useState<Over | null>(null);
  const [unfolded, setUnfolded] = useState<ReadonlySet<string>>(new Set());
  const [atEnd, setAtEnd] = useState(true);
  const [find, setFind] = useState<{ readonly text: string; readonly index: number } | null>(null);
  const [store] = useState(createRowStore);
  const [makeRows] = useState(createRowMaker);
  const [folds] = useState(() => new Map<string, boolean>());

  // Another conversation runs in the terminal now, or this one went on.
  const running = isRunning(entries, session.activityState) && !state.stored;
  const waiting = session.activityState === "waiting";
  const visit = useMemo(() => (chat && state.phase === "shown" && !state.stored ? chat.visit.look(entries, atEnd) : null), [chat, state.phase, state.stored, entries, atEnd]);
  const unread = visit?.unread ?? null;
  useEffect(() => {
    if (visit) chat?.keep(visit.seen);
  }, [chat, visit, page]);
  useAnnouncer(entries, running ? activityOf(entries.at(-1), waiting) : null, level, visit !== null);

  const finding = find !== null && find.text !== "";
  const rows = useMemo(() => makeRows(entries, { visibility, unfolded, finding, running, waiting, unread }), [makeRows, entries, visibility, unfolded, finding, running, waiting, unread]);
  // The list starts at the end of what is there when it appears.
  if (store.keys().length === 0) store.set(rows);
  useLayoutEffect(() => store.set(rows), [store, rows]);

  const sought = find?.text ?? "";
  const matches = useMemo(() => (sought ? rows.flatMap((row) => matchesIn(wordsOf(row), sought).map(() => row.key)) : []), [rows, sought]);
  const at = find && matches.length > 0 ? ((find.index % matches.length) + matches.length) % matches.length : 0;
  const findRow = matches[at] ?? null;
  const look = useMemo((): ChatLook => ({ drawsMath, find: sought, findRow }), [drawsMath, sought, findRow]);
  useEffect(() => {
    if (findRow) list.current?.toRow(findRow);
  }, [findRow, at]);

  const jump = useRef<string | null>(null);
  useEffect(() => {
    jump.current ??= takeJump(shown.machine, session.sessionId);
    const row = jump.current && rows.find(({ entry }) => entry === jump.current);
    if (!row) return;
    jump.current = null;
    list.current?.toRow(row.key);
  }, [rows, shown.machine, session.sessionId]);

  const lane = useMemo((): ChatLane | null => chat && {
    machine: shown.machine, session, link, target: state.target,
    capabilities: state.identity?.capabilities ?? [],
    onFrame: computer.onFrame,
    refreshTarget: chat.history.refreshTarget,
  }, [chat, shown.machine, session, link, computer, state.target, state.identity]);
  const empty = entries.length === 0;
  const controls = page?.composer ?? null;
  const facts = useMemo((): TranscriptFacts => ({ empty, running, composer: controls, contextTokens: contextTokensOf(entries), sentPrompts: sentPrompts(entries) }), [empty, running, controls, entries]);
  const transcript = useMemo(() => handleOf(chat, list), [chat]);
  const actions = useActionsOf({
    chat, target: state.target, folds, setOver, setUnfolded, notify,
    quote: Composer ? ({ entry, text }) => composer.current?.quote({ messageId: entry, text }) : null,
    openFile: (path, line) => {
      if (host) (navigation as unknown as { navigate(name: "FileViewer", params: FilesParams["FileViewer"]): void }).navigate("FileViewer", { computer: host, place: { sessionId: session.sessionId }, path, line });
    },
  });
  const onStart = useCallback(() => void chat?.history.loadOlder(), [chat]);

  const closeFind = () => setFind(null);
  const openSession = (found: { sessionId: string; daemonEpoch: string | null }, message: string): boolean => {
    const there = findSession(place.section, found);
    if (!there) return false;
    jumpTo(shown.machine, found.sessionId, message);
    setOver(null);
    if (found.sessionId === session.sessionId) {
      const row = rows.find(({ entry }) => entry === message);
      if (row) list.current?.toRow(row.key);
    } else navigation.navigate("Session", targetOf(there.place, there.session, titlesOf(there.place).get(there.session.sessionId)));
    return true;
  };

  const connected = link.connection() !== null;
  const label = place.label;
  const body = (): ReactElement => {
    if (!empty && chat) {
      return (
        <TranscriptList
          ref={list}
          store={store}
          onStart={onStart}
          onAtEnd={setAtEnd}
          header={<Start state={state} onOlder={onStart} />}
          footer={state.cut ? <View style={styles.centered}><Button testID="show-newest" label={say.newer} onPress={transcript.scrollToEnd} /></View> : null}
        />
      );
    }
    if (problem === "load") return <ErrorNote message={say.problem.load} action={{ label: say.retry, onPress: transcript.refresh }} />;
    if (problem === "unavailable" || problem === "noAgent") return <EmptyState title={say.problem[problem]} />;
    if (state.phase === "opening") return <Loading label={connected ? say.loading : say.connecting} />;
    return <Hero place={label} note={problem === "notStarted" ? say.problem.notStarted : undefined} onPrompt={Composer && lane?.target ? (prompt) => composer.current?.send(prompt) : null} />;
  };
  const disclosure = page && !empty ? referenceHistoryDisclosure(page) : null;

  return (
    <ActionsContext value={actions}>
      <LookContext value={look}>
        <View
          testID="session"
          // The message box keeps clear of the edge itself, as the keyboard takes that room.
          style={[styles.fill, { paddingBottom: Composer ? 0 : bottom }]}
          onKeyDown={({ nativeEvent: { key, ctrlKey, metaKey } }) => {
            if (key === "PageUp" || key === "PageDown") list.current?.page(key === "PageUp" ? -1 : 1);
            else if (key.toLowerCase() === "f" && (ctrlKey || metaKey)) setFind((now) => now ?? { text: "", index: -1 });
          }}
        >
          <KeyboardAvoidingView behavior="padding" automaticOffset style={styles.fill}>
            <Top branch={place.node.branch?.replace(/^refs\/heads\//, "") ?? null} pullRequest={place.node.pullRequest ?? null} onPullRequest={actions.openLink} onOptions={() => setOver({ kind: "options" })} />
            {find ? (
              <FindBar
                found={{ count: matches.length, index: matches.length > 0 ? at + 1 : 0, more: false }}
                onFind={(text, step) => setFind(step === 0 ? { text: soughtIn(text), index: -1 } : { text: soughtIn(text), index: at + step })}
                onClose={closeFind}
              />
            ) : null}
            {state.stored ? <Text testID="stored" variant="caption" color="textSecondary" style={styles.note}>{say.stored}</Text> : null}
            {disclosure ? <Text testID="disclosure" variant="caption" color="textSecondary" style={styles.note}>{disclosure}</Text> : null}
            {problem === "refresh" || problem === "older" ? <ErrorNote message={say.problem[problem]} action={{ label: say.retry, onPress: problem === "older" ? onStart : transcript.refresh }} /> : null}
            <View style={styles.fill}>
              {body()}
              {!empty && (!atEnd || state.cut) ? (
                <View style={styles.pill} pointerEvents="box-none">
                  <Button testID="scroll-to-end" icon="expand" label={unread ? say.newMessages : say.toEnd} onPress={transcript.scrollToEnd} />
                </View>
              ) : null}
            </View>
            {Composer && lane ? <Composer ref={composer} lane={lane} facts={facts} transcript={transcript} /> : null}
          </KeyboardAvoidingView>
        </View>
        {over?.kind === "options" ? (
          <OptionsSheet
            onFind={() => {
              setOver(null);
              setFind({ text: "", index: -1 });
            }}
            onHistory={computer.state().capabilities.includes(SEARCH_CAPABILITY) ? () => setOver({ kind: "history" }) : null}
            onClose={() => setOver(null)}
          />
        ) : null}
        {over?.kind === "history" ? <HistorySearch requests={computer.requests} canRead={computer.state().capabilities.includes(READ_CAPABILITY)} onSession={openSession} onClose={() => setOver(null)} /> : null}
        {over?.kind === "select" ? <SelectText message={over.message} onQuote={actions.quote && ((message) => (setOver(null), actions.quote?.(message)))} onClose={() => setOver(null)} /> : null}
        {over?.kind === "picture" ? <PictureViewer picture={over.picture} onClose={() => setOver(null)} /> : null}
      </LookContext>
    </ActionsContext>
  );
}

function handleOf(chat: OpenChat | null, list: { readonly current: ListHandle | null }): TranscriptHandle {
  const scrollToEnd = () => {
    chat?.history.showNewest();
    list.current?.toEnd();
  };
  return {
    showOutgoing(message) {
      chat?.visit.answered();
      chat?.history.showOutgoing(message);
      scrollToEnd();
    },
    withdrawOutgoing: (id) => chat?.history.withdrawOutgoing(id),
    refresh: () => chat?.history.refresh(),
    scrollToEnd,
  };
}

/** Above the first message: how to get the ones before it. */
function Start({ state: { older, stored, page }, onOlder }: { state: ReturnType<typeof useChat>[1]; onOlder: () => void }) {
  if (stored) return null;
  if (older === "loading") return <Loading label={say.loadingOlder} inline />;
  if (older === "more") return <View style={styles.centered}><Button testID="load-older" label={say.older} onPress={onOlder} /></View>;
  return page && page.availability !== "native" ? null : <Divider testID="beginning" label={say.beginning} />;
}

type ActionsPorts = {
  chat: OpenChat | null;
  target: ReturnType<typeof useChat>[1]["target"];
  folds: Map<string, boolean>;
  setOver: (over: Over | null) => void;
  setUnfolded: (change: (before: ReadonlySet<string>) => ReadonlySet<string>) => void;
  notify: (message: string) => void;
  quote: ((message: MessageText) => void) | null;
  openFile: (path: string, line?: number) => void;
};

/** Stays the same object while the chat and its computer do, so that a new word does not redraw every row. */
function useActionsOf(ports: ActionsPorts): ChatActions {
  const { chat, target } = ports;
  const latest = useRef(ports);
  latest.current = ports;
  const writes = ports.quote !== null;
  return useMemo((): ChatActions => {
    const { folds, setOver, setUnfolded } = latest.current;
    const pictures = new Map<string, Promise<HostImage>>();
    const loadImage = chat && target ? (ref: Picture["ref"], original: boolean) => {
      const key = `${original ? "original" : "preview"}/${ref.ref}`;
      const known = pictures.get(key);
      if (known) return known;
      const loading = chat.history.requests.image(target, ref.ref, original);
      pictures.set(key, loading);
      loading.catch(() => pictures.delete(key));
      if (pictures.size > PICTURES) pictures.delete(pictures.keys().next().value!);
      return loading;
    } : null;
    const original = ({ ref, preview }: Picture) => (preview && !preview.thumbnail ? Promise.resolve(preview) : loadImage ? loadImage(ref, true) : Promise.reject(new Error("no computer")));
    return {
      folds,
      loadOutput: chat && target ? (ref) => chat.history.requests.payload(target, ref) : null,
      loadImage,
      openLink: (href) => openLink({ path: "", openFile: latest.current.openFile, notify: latest.current.notify }, documentLink(href)),
      openPicture: (picture) => setOver({ kind: "picture", picture }),
      sharePicture: (picture) => void original(picture).then(sharePicture).catch(() => latest.current.notify(say.image.shareFailed)),
      copyPicture: (picture) =>
        void original(picture).then(copyPicture).then(
          () => {
            haptic("success");
            latest.current.notify(strings.files.imageCopied);
          },
          () => latest.current.notify(strings.files.imageCopyFailed),
        ),
      selectText: (message) => setOver({ kind: "select", message }),
      quote: writes ? (message) => latest.current.quote?.(message) : null,
      async copy(text) {
        const done = await Clipboard.setStringAsync(text).catch(() => false);
        if (done) haptic("success");
        else latest.current.notify(say.copyFailed);
        return done;
      },
      toggleWork: (entry) =>
        setUnfolded((before) => {
          const next = new Set(before);
          if (!next.delete(entry)) next.add(entry);
          return next;
        }),
    };
  }, [chat, target, writes]);
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  note: { paddingHorizontal: space.l, paddingBottom: space.s },
  centered: { alignItems: "center", paddingVertical: space.s },
  pill: { position: "absolute", bottom: space.s, left: 0, right: 0, alignItems: "center" },
});
