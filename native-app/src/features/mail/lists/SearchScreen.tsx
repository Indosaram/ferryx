import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, EmptyState, ErrorNote, IconButton, Loading, type MenuAction, MenuButton, Row, RowGroup, Screen, space, SwitchRow, Text, TextField } from "../../../ui";
import { useAccount, usePhoneData } from "../../account/AccountProvider";
import { type Mailbox, mailError, useMailStore, useMessages, type Wire } from "../data";
import { useNotices } from "../reader/Notices";
import { Messages } from "./Messages";
import type { MailParams } from "./params";
import { buildSearchSuggestions, cleanFilters, type Filters, isDay, parseRecent, queryOf, remember, scopeOf, wordsOf, written } from "./search";
import { listWords } from "./words";

const PAUSE_MS = 300;
const say = listWords.find;
type SearchBox = Extract<Mailbox, { kind: "search" }>;

/** Looks for mail on the phone while the person types, and on the mail server when asked to. */
export function SearchScreen({ route: { params } }: NativeStackScreenProps<MailParams, "MailSearch">) {
  const { data } = useAccount();
  const { source } = useMailStore();
  const stored = usePhoneData((phone) => phone.preference("mailSearches"));
  const recent = useMemo(() => parseRecent(stored), [stored]);
  const [query, setQuery] = useState(params?.query ?? "");
  const [caret, setCaret] = useState(query.length);
  const [typing, setTyping] = useState(!params?.query);
  const [filters, setFilters] = useState<Filters>({});
  const [narrowing, setNarrowing] = useState(false);
  const here = scopeOf(params?.scope?.mailbox);
  const [everywhere, setEverywhere] = useState(!here.account_id);
  const [server, setServer] = useState(false);
  const [searched, setSearched] = useState({ query, filters });
  const [contacts, setContacts] = useState<readonly string[]>([]);
  const [folders, setFolders] = useState<readonly string[]>([]);

  // A search answers what was typed once the typing pauses.
  useEffect(() => {
    const timer = setTimeout(() => setSearched({ query, filters }), PAUSE_MS);
    return () => clearTimeout(timer);
  }, [query, filters]);
  useEffect(() => setServer(false), [searched, everywhere]);

  const word = /(?:^|\s)(?:from|to):"?([^\s"]*)$/i.exec(query.slice(0, caret))?.[1];
  useEffect(() => {
    if (word === undefined) return;
    let current = true;
    source.call("SearchContacts", here.account_id ?? "", word, 6).then(
      (found) => current && setContacts(found.map(({ email }) => email)),
      () => undefined,
    );
    return () => {
      current = false;
    };
  }, [source, here.account_id, word]);
  useEffect(() => {
    source
      .call("ListAccounts")
      .then((accounts) => Promise.all(accounts.map(({ id }) => source.call("ListFolders", id))))
      .then(
        (all) => setFolders([...new Set(all.flat().map(({ name }) => name))]),
        () => undefined,
      );
  }, [source]);

  const scope = everywhere ? {} : here;
  const { asks, words } = wordsOf(searched.query);
  const wanted = queryOf(searched.query, searched.filters, scope);
  const active = Object.keys(cleanFilters(filters)).length;
  // Words that are being typed show what they find; an operator shows what it can be completed with.
  const completing = typing && (query === "" || /(?:^|\s)(?:from|to|has|is|in):"?[^\s"]*$/i.test(query.slice(0, caret)));
  const suggestions = completing ? buildSearchSuggestions(query, caret, recent.filter((one) => one.query).map((one) => one.query), contacts, folders) : [];
  const keep = () => {
    const entry = { query: searched.query.trim(), filters: cleanFilters(searched.filters) };
    data.setPreference("mailSearches", JSON.stringify(remember(recent, entry))).catch(() => console.warn("[mail] the search was not remembered"));
  };
  const where: MenuAction[] = [
    { label: say.everywhere, selected: everywhere, onSelect: () => setEverywhere(true) },
    ...(here.account_id && params?.scope ? [{ label: params.scope.title, selected: !everywhere, onSelect: () => setEverywhere(false) }] : []),
  ];

  return (
    <View style={styles.page} testID="mail-search">
      <View style={styles.bar}>
        <View style={styles.fill}>
          <TextField
            testID="mail-search-text"
            label={listWords.search}
            value={query}
            onChangeText={(text) => {
              setQuery(text);
              setCaret(text.length);
              setTyping(true);
            }}
            onSelectionChange={({ nativeEvent }) => setCaret(nativeEvent.selection.end)}
            onFocus={() => setTyping(true)}
            onSubmitEditing={() => {
              setTyping(false);
              setSearched({ query, filters });
            }}
            returnKeyType="search"
            autoFocus={!params?.query}
            autoCapitalize="none"
            autoCorrect={false}
            clearButtonMode="while-editing"
          />
        </View>
        {where.length > 1 ? <MenuButton icon="folder" label={say.where} actions={where} /> : null}
        <IconButton testID="mail-search-filters" icon={active > 0 ? "filterOn" : "filter"} label={active > 0 ? `${say.filters}, ${active}` : say.filters} onPress={() => setNarrowing(!narrowing)} />
      </View>
      {narrowing ? (
        <FilterPanel filters={filters} onChange={setFilters} onClose={() => setNarrowing(false)} />
      ) : suggestions.length > 0 ? (
        <Screen>
          <RowGroup>
            {suggestions.map(({ id, kind, label, detail, insertText, keepOpen }) => (
              <Row
                key={id}
                icon={kind === "recent" ? "clock" : "search"}
                title={label}
                detail={detail}
                onPress={() => {
                  setQuery(insertText);
                  setCaret(insertText.length);
                  setTyping(keepOpen);
                }}
              />
            ))}
          </RowGroup>
          <Text variant="caption" color="textSecondary" style={styles.hint}>
            {say.idle}
          </Text>
        </Screen>
      ) : asks && words ? (
        <Asked key={words} words={words} scope={scope} />
      ) : wanted ? (
        <Results key={JSON.stringify([wanted, server])} box={{ kind: "search", query: wanted, server }} text={words} saved={written(searched)} onServer={server ? undefined : () => setServer(true)} onFound={keep} />
      ) : (
        <EmptyState title={listWords.search} message={say.idle} />
      )}
    </View>
  );
}

type ResultsProps = { box: SearchBox; text: string; saved: string; onServer?: () => void; onFound: () => void };

function Results({ box, text, saved, onServer, onFound }: ResultsProps) {
  const { value, error, refresh, loadMore } = useMessages(box);
  const found = useRef(onFound);
  found.current = onFound;
  const any = (value?.messages.length ?? 0) > 0;
  useEffect(() => {
    if (any) found.current();
  }, [any]);
  if (!value) {
    return error ? <EmptyState title={say.failed} action={{ label: listWords.retry, onPress: () => void refresh() }} /> : <Loading label={listWords.search} />;
  }
  const more = onServer ? <Button testID="mail-search-server" kind="plain" icon="search" label={say.server} onPress={onServer} /> : null;
  return (
    <Messages
      testID="mail-results"
      messages={value.messages}
      mailbox={box}
      refreshing={false}
      reread={refresh}
      onEnd={() => void loadMore()}
      header={
        <View style={styles.head}>
          {error ? <ErrorNote message={say.failed} action={{ label: listWords.retry, onPress: () => void refresh() }} /> : null}
          {any ? (
            <Text variant="caption" color="textSecondary" accessibilityLiveRegion="polite" style={styles.hint}>
              {box.server ? `${say.serverResults}: ` : ""}
              {say.results(value.messages.length, value.hasMore)}
            </Text>
          ) : null}
          <View style={styles.tools}>
            {any ? more : null}
            <SaveSearch query={saved} />
          </View>
        </View>
      }
      empty={
        <View>
          <EmptyState title={say.none} message={text ? say.noneFor(text) : say.noneFilter} />
          {more}
        </View>
      }
    />
  );
}

/** The assistant finds mail from a sentence. */
function Asked({ words, scope }: { words: string; scope: Pick<Wire.SearchQuery, "account_id" | "folder_id"> }) {
  const { source } = useMailStore();
  const [found, setFound] = useState<readonly Wire.EmailSummary[] | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [tries, setTries] = useState(0);
  const { account_id: account, folder_id: folder } = scope;
  useEffect(() => {
    let current = true;
    setProblem(null);
    source.call("NaturalLanguageSearch", { query: words, account_id: account, folder_id: folder }).then(
      ({ emails }) => current && setFound(emails),
      (error: unknown) => current && setProblem(mailError(error).message || say.failed),
    );
    return () => {
      current = false;
    };
  }, [source, words, account, folder, tries]);
  if (problem) return <EmptyState title={say.failed} message={problem} action={{ label: listWords.retry, onPress: () => setTries(tries + 1) }} />;
  if (!found) return <Loading label={listWords.search} />;
  return (
    <Messages
      testID="mail-results"
      messages={found}
      mailbox={{ kind: "search", query: { query: words } }}
      refreshing={false}
      reread={async () => setTries((now) => now + 1)}
      empty={<EmptyState title={say.none} message={say.noneFor(words)} />}
    />
  );
}

function SaveSearch({ query }: { query: string }) {
  const { source } = useMailStore();
  const notices = useNotices();
  const [name, setName] = useState<string | null>(null);
  if (name === null) return <Button kind="plain" icon="bookmark" label={say.save} onPress={() => setName("")} />;
  const save = async () => {
    try {
      await source.call("SaveSearch", name.trim(), query, "");
      setName(null);
      notices.say(say.saved);
    } catch {
      notices.fail(say.saveFailed);
    }
  };
  return (
    <View style={styles.bar}>
      <View style={styles.fill}>
        <TextField label={say.name} value={name} onChangeText={setName} autoFocus onSubmitEditing={() => void (name.trim() && save())} />
      </View>
      <IconButton icon="check" label={say.save} disabled={!name.trim()} onPress={() => void save()} />
      <IconButton icon="close" label={listWords.cancel} onPress={() => setName(null)} />
    </View>
  );
}

function FilterPanel({ filters, onChange, onClose }: { filters: Filters; onChange: (filters: Filters) => void; onClose: () => void }) {
  const text = (name: "from" | "to" | "dateFrom" | "dateTo", label: string, day = false) => (
    <TextField
      label={label}
      value={filters[name] ?? ""}
      onChangeText={(value) => onChange({ ...filters, [name]: value })}
      error={day && !isDay(filters[name]) ? say.badDay : undefined}
      help={day ? listWords.time.dayHelp : undefined}
      autoCapitalize="none"
      autoCorrect={false}
    />
  );
  const flag = (name: "hasAttachment" | "isUnread" | "isStarred", label: string) => <SwitchRow title={label} on={filters[name] ?? false} onChange={(on) => onChange({ ...filters, [name]: on })} />;
  const days = isDay(filters.dateFrom) && isDay(filters.dateTo);
  return (
    <Screen testID="mail-filters">
      <View style={styles.panel}>
        {text("from", say.from)}
        {text("to", say.to)}
        {text("dateFrom", say.after, true)}
        {text("dateTo", say.before, true)}
      </View>
      <RowGroup>
        {flag("hasAttachment", say.attachment)}
        {flag("isUnread", say.unread)}
        {flag("isStarred", say.starred)}
      </RowGroup>
      <View style={styles.panel}>
        <Button kind="primary" wide label={say.apply} disabled={!days} onPress={onClose} />
        {Object.keys(cleanFilters(filters)).length > 0 ? <Button kind="plain" wide label={say.clear} onPress={() => onChange({})} /> : null}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1 },
  fill: { flex: 1 },
  bar: { flexDirection: "row", alignItems: "flex-end", gap: space.s, paddingHorizontal: space.l, paddingVertical: space.s },
  hint: { paddingHorizontal: space.l, paddingVertical: space.s },
  head: { gap: space.xs },
  tools: { flexDirection: "row", flexWrap: "wrap" },
  panel: { gap: space.m, padding: space.l },
});
