import { useEffect, useRef, useState } from "react";
import { FlatList, ScrollView, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../../strings";
import { Button, EmptyState, ErrorNote, IconButton, List, Loading, Menu, radius, Row, SwitchRow, space, Text, TextField, Touch, useTheme } from "../../../../ui";
import type { Requests } from "../../../worktrees/requests";
import { Markdown } from "../markdown/Markdown";
import { Overlay } from "../Overlay";
import { type Hit, type HitPage, isTag, type Message, PROVIDERS, type Query, readConversation, searchHistory, sessionOf } from "./requests";

const say = strings.chat.history;
const when = (at: number) => new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(at);
const MAX_PAGES = 20;

export type HistorySearchProps = {
  requests: Requests;
  canRead: boolean;
  /** Goes to a session at a message. False where the phone does not list that session. */
  onSession: (session: { readonly sessionId: string; readonly daemonEpoch: string | null }, message: string) => boolean;
  onClose: () => void;
};

export function HistorySearch({ requests, canRead, onSession, onClose }: HistorySearchProps) {
  const [hit, setHit] = useState<Hit | null>(null);
  // The list stays under the conversation, as it was left.
  return (
    <Overlay testID="history-search" title={say.title} onClose={onClose} actions={hit ? <IconButton testID="history-back" icon="back" label={say.back} onPress={() => setHit(null)} /> : null}>
      <View style={hit ? styles.hidden : styles.fill}>
        <Search requests={requests} onHit={setHit} />
      </View>
      {hit ? <Conversation requests={requests} canRead={canRead} hit={hit} onSession={onSession} /> : null}
    </Overlay>
  );
}

type Found = { readonly kind: "none" | "searching" | "failed" } | ({ readonly kind: "found"; readonly query: Query; readonly more: "ready" | "loading" | "failed" } & HitPage);

function Search({ requests, onHit }: { requests: Requests; onHit: (hit: Hit) => void }) {
  const [text, setText] = useState("");
  const [tag, setTag] = useState("");
  const [provider, setProvider] = useState<string | null>(null);
  const [mine, setMine] = useState(true);
  const [found, setFound] = useState<Found>({ kind: "none" });
  const run = useRef(0);
  const wrongTag = tag.trim() !== "" && !isTag(tag.trim());

  const search = async (change: Partial<Query> = {}) => {
    const query: Query = { text: text.trim(), provider, mine, tag: tag.trim(), ...change };
    if (!query.text || wrongTag) return;
    const mineRun = (run.current += 1);
    setFound({ kind: "searching" });
    const next = await searchHistory(requests, query, null).then((page): Found => ({ kind: "found", query, more: "ready", ...page }), (): Found => ({ kind: "failed" }));
    if (mineRun === run.current) setFound(next);
  };
  const more = async () => {
    if (found.kind !== "found" || !found.next || found.more === "loading") return;
    const mineRun = run.current;
    setFound({ ...found, more: "loading" });
    const next = await searchHistory(requests, found.query, found.next).then(
      (page): Found => ({ ...found, ...page, more: "ready", hits: [...found.hits, ...page.hits.filter(({ key }) => !found.hits.some((known) => known.key === key))] }),
      (): Found => ({ ...found, more: "failed" }),
    );
    if (mineRun === run.current) setFound(next);
  };
  const pick = (next: string | null) => {
    setProvider(next);
    if (found.kind !== "none") void search({ provider: next });
  };
  const form = (
    <View style={styles.form}>
      <TextField testID="history-query" label={say.label} value={text} onChangeText={setText} returnKeyType="search" autoCapitalize="none" onSubmitEditing={() => void search()} />
      <TextField testID="history-tag" label={say.tag} value={tag} onChangeText={setTag} autoCapitalize="none" autoCorrect={false} error={wrongTag ? say.tagInvalid : undefined} onSubmitEditing={() => void search()} />
      <Menu actions={[{ label: say.agents, selected: provider === null, onSelect: () => pick(null) }, ...PROVIDERS.map((name) => ({ label: name, selected: provider === name, onSelect: () => pick(name) }))]}>
        {(open) => (
          <View>
            <Row testID="history-agent" title={say.agent} value={provider ?? say.agents} onPress={open ?? undefined} />
          </View>
        )}
      </Menu>
      <SwitchRow
        testID="history-mine"
        title={say.mine}
        on={mine}
        onChange={(on) => {
          setMine(on);
          if (found.kind !== "none") void search({ mine: on });
        }}
      />
      <Button testID="history-run" kind="primary" wide label={say.search} disabled={!text.trim() || wrongTag} busy={found.kind === "searching"} onPress={() => void search()} />
      {found.kind === "found" ? <Text testID="history-coverage" variant="caption" color="textSecondary">{say.coverage(found.coverage.searched, found.coverage.full, found.coverage.left)}</Text> : null}
    </View>
  );
  return (
    <List
      testID="history-hits"
      data={found.kind === "found" ? found.hits : []}
      keyOf={({ key }) => key}
      estimatedItemSize={92}
      renderItem={(hit) => <HitRow hit={hit} onPress={() => onHit(hit)} />}
      header={form}
      empty={
        found.kind === "searching" ? <Loading label={say.searching} inline />
        : found.kind === "failed" ? <ErrorNote message={say.failed} action={{ label: strings.chat.retry, onPress: () => void search() }} />
        : found.kind === "found" ? <EmptyState title={say.none} />
        : undefined
      }
      footer={
        found.kind === "found" && found.next ? (
          <View style={styles.more}>
            {found.more === "failed" ? <ErrorNote message={say.failed} /> : null}
            <Button testID="history-more" label={say.more} busy={found.more === "loading"} onPress={() => void more()} />
          </View>
        ) : undefined
      }
    />
  );
}

function HitRow({ hit, onPress }: { hit: Hit; onPress?: () => void }) {
  const { colors } = useTheme();
  return (
    <Touch testID="history-hit" disabled={!onPress} onPress={onPress} style={styles.hit}>
      <Text variant="caption" color="textSecondary">{[hit.provider, say.role(hit.role), hit.at === null ? null : when(hit.at)].filter(Boolean).join(" · ")}</Text>
      <Text numberOfLines={3}>
        {hit.snippet.map(({ text, match }, index) => (match ? <Text key={index} testID="history-match" style={{ backgroundColor: colors.warning, color: colors.screen }}>{text}</Text> : text))}
      </Text>
    </Touch>
  );
}

type Read = { readonly messages: readonly Message[]; readonly next: string | null; readonly state: "loading" | "ready" | "failed" };

function Conversation({ requests, canRead, hit, onSession }: Pick<HistorySearchProps, "requests" | "canRead" | "onSession"> & { hit: Hit }) {
  const { colors } = useTheme();
  const { bottom } = useSafeAreaInsets();
  const { entryKey, message } = hit;
  const readable = canRead && entryKey !== null;
  const [read, setRead] = useState<Read>({ messages: [], next: null, state: "loading" });
  const [session, setSession] = useState<"looking" | "opening" | "closed">("looking");
  const over = useRef(false);

  const load = async (before: Read, until: string | null): Promise<void> => {
    let now: Read = { ...before, state: "loading" };
    setRead(now);
    try {
      // The match may be far into the conversation: it is read up to there at once.
      const seen = new Set<string>();
      let pages = 0;
      do {
        if (now.next) seen.add(now.next);
        const page = await readConversation(requests, entryKey!, now.next);
        if (over.current) return;
        pages += 1;
        // A computer that names a place again would be read for ever.
        now = { messages: [...now.messages, ...page.messages], next: page.next && seen.has(page.next) ? null : page.next, state: "loading" };
      } while (until !== null && now.next && pages < MAX_PAGES && !now.messages.some(({ id }) => id === until));
      setRead({ ...now, state: "ready" });
    } catch {
      if (!over.current) setRead({ ...now, state: "failed" });
    }
  };
  useEffect(() => {
    over.current = false;
    if (readable) void load({ messages: [], next: null, state: "loading" }, message);
    return () => {
      over.current = true;
    };
  }, [entryKey, message, readable]);

  const open = async () => {
    setSession("opening");
    const found = await sessionOf(requests, hit.conversation).catch(() => null);
    if (!over.current && !(found && onSession(found, message))) setSession("closed");
  };
  const index = read.messages.findIndex(({ id }) => id === message);
  const list = useRef<FlatList<Message>>(null);
  const placed = useRef(false);
  /** The conversation opens at the match. */
  const place = () => {
    if (placed.current) return;
    placed.current = true;
    list.current?.scrollToIndex({ index, animated: false, viewPosition: 0.1 });
  };
  // While the match is looked for there is nothing to show yet.
  const shown = read.messages.length > 0 && (index >= 0 || read.state !== "loading");
  return (
    <>
      {!readable ? <ScrollView contentContainerStyle={styles.form}><HitRow hit={hit} /><Text color="textSecondary">{say.unreadable}</Text></ScrollView> : null}
      {readable && !shown && read.state === "loading" ? <Loading label={say.loading} /> : null}
      {read.state === "failed" ? <ErrorNote message={say.readFailed} action={{ label: strings.chat.retry, onPress: () => void load(read, message) }} /> : null}
      {shown ? (
        <FlatList
          ref={list}
          testID="history-conversation"
          data={read.messages}
          keyExtractor={({ id }, at) => `${at}/${id}`}
          // Everything up to the match is drawn, so that the place to scroll to is known.
          initialNumToRender={Math.max(10, index + 5)}
          onScrollToIndexFailed={({ index: to, averageItemLength }) => list.current?.scrollToOffset({ offset: to * averageItemLength, animated: false })}
          renderItem={({ item }) => (
            <View testID={item.id === message ? "history-target" : undefined} onLayout={item.id === message ? place : undefined} style={[styles.message, item.id === message && { backgroundColor: colors.surface, borderRadius: radius.control }]}>
              <Text variant="caption" color="textSecondary">{say.role(item.role)}</Text>
              <Markdown text={item.text} />
            </View>
          )}
          ListFooterComponent={read.next ? <View style={styles.more}><Button testID="history-read-more" label={say.more} busy={read.state === "loading"} onPress={() => void load(read, null)} /></View> : undefined}
        />
      ) : null}
      <View style={[styles.bar, { borderTopColor: colors.border, paddingBottom: bottom + space.m }]}>
        {session === "closed" ? <Text testID="history-closed" variant="secondary" color="textSecondary">{say.closed}</Text> : <Button testID="history-open" kind="primary" wide label={say.openSession} busy={session === "opening"} onPress={() => void open()} />}
      </View>
    </>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  hidden: { display: "none" },
  form: { padding: space.l, gap: space.m },
  hit: { paddingHorizontal: space.l, paddingVertical: space.m, gap: space.xs },
  more: { padding: space.l, gap: space.m, alignItems: "center" },
  message: { padding: space.l, gap: space.xs },
  bar: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.l, paddingTop: space.m },
});
