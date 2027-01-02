import { useIsFocused, useNavigation } from "@react-navigation/native";
import { useEffect, useMemo, useRef, useState } from "react";
import { Platform, RefreshControl, StyleSheet, View } from "react-native";
import { KeyboardAwareScrollView, type KeyboardAwareScrollViewRef } from "react-native-keyboard-controller";

import { useAccounts, useMailStore, useThread, type Wire } from "../data";
import { Button, CONTENT_WIDTH, ErrorNote, MenuButton, space, useTheme } from "../../../ui";
import { AssistantPanel, Labels, PrivateNote, QuickReply, Receipt, TranslationBar } from "./Extras";
import { MessageCard, MessageContent, OtherMessage, Subject } from "./MessageCard";
import { oldestFirst, openAtFirst, replyRecipients, replySubject, replyThreading } from "./message";
import { useNotices } from "./Notices";
import type { ReaderNavigation } from "./params";
import { usePorts } from "./ports";
import { Security } from "./Security";
import { type Handlers, Toolbar } from "./Toolbar";
import { useAssistant } from "./useAssistant";
import { useMessageActions } from "./useMessageActions";
import { useSecurity } from "./useSecurity";
import { useTranslation } from "./useTranslation";
import { readerWords as say } from "./words";

/** An open message with the rest of its conversation. Use the id of the message as its `key`. */
export function Conversation({ detail, refreshing, onRefresh }: { detail: Wire.EmailDetail; refreshing: boolean; onRefresh: () => void }) {
  const { email } = detail;
  const navigation = useNavigation<ReaderNavigation>();
  const ports = usePorts();
  const { colors } = useTheme();
  const thread = useThread(email.message_id ? email : null);
  const others = thread.value;
  const messages = useMemo(() => {
    const all = oldestFirst(others ?? []);
    return all.some(({ id }) => id === email.id) ? all : oldestFirst([...all, email]);
  }, [others, email]);

  const security = useSecurity(email);
  const translation = useTranslation(email);
  const assistant = useAssistant(email);
  const pinned = others?.find(({ id }) => id === email.id)?.is_pinned ?? false;
  const actions = useMessageActions(email, { pinned, onLeave: () => navigation.isFocused() && navigation.goBack() });
  const open = useOpenMessages(messages, email.id);
  const visit = useVisits();
  const scroll = useRef<KeyboardAwareScrollViewRef>(null);
  const placed = useRef(false);

  const { opened } = ports;
  const latest = useRef(email);
  latest.current = email;
  useEffect(() => opened?.(latest.current), [opened, email.id]);

  const { compose, star, muted } = actions;
  const handlers: Handlers = {
    archive: { run: actions.archive },
    reply: compose && { run: () => void compose({ kind: "reply", email, all: false }) },
    "reply-ai": assistant.draft && { run: () => void assistant.draft?.(), busy: assistant.working.has("draft") },
    forward: compose && { run: () => void compose({ kind: "forward", email }) },
    star: { run: () => star(email), on: email.is_starred },
    delete: { run: actions.remove },
    print: { run: actions.print },
    pin: { run: actions.pin, on: actions.pinned },
    snooze: ports.snooze && { run: () => ports.snooze?.(email.id) },
    remind: ports.remind && { run: () => ports.remind?.(email.id) },
    delegate: { run: () => navigation.navigate("MailDelegate", { emailId: email.id, accountId: email.account_id }) },
    mute: actions.mute && { run: actions.mute, on: muted },
  };
  const ai = say.assistant;

  const chosenContent = (
    <MessageContent detail={detail} decrypted={security.decrypted} translation={translation}>
      <Receipt email={email} />
      <Labels email={email} visit={visit} />
      <View style={styles.assistant}>
        <MenuButton
          testID="mail-assistant"
          icon="assistant"
          label={ai.menu}
          actions={[
            { label: ai.summarize, disabled: assistant.working.has("summary"), onSelect: () => void assistant.summarize() },
            ...(assistant.draft ? [{ label: ai.draft, disabled: assistant.working.has("draft"), onSelect: () => void assistant.draft?.() }] : []),
            { label: ai.classify, disabled: assistant.working.has("category"), onSelect: () => void assistant.classify() },
            ...(translation.available ? [{ label: ai.translate, disabled: translation.working, onSelect: () => void translation.start() }] : []),
          ]}
        />
      </View>
      <AssistantPanel assistant={assistant} />
      <TranslationBar translation={translation} />
      <Security security={security} />
      {ports.invite?.(detail)}
      <PrivateNote emailId={email.id} />
    </MessageContent>
  );

  return (
    <View style={styles.screen}>
      <KeyboardAwareScrollView
        ref={scroll}
        testID="mail-conversation"
        contentInsetAdjustmentBehavior="automatic"
        keyboardDismissMode={Platform.OS === "ios" ? "interactive" : "on-drag"}
        keyboardShouldPersistTaps="handled"
        bottomOffset={space.xl}
        // A message above that grows while it loads does not push away what is being read.
        maintainVisibleContentPosition={{ minIndexForVisible: 1 }}
        refreshControl={
          <RefreshControl
            refreshing={refreshing}
            onRefresh={() => {
              onRefresh();
              void thread.refresh();
            }}
            tintColor={colors.textSecondary}
          />
        }
        contentContainerStyle={styles.list}
      >
        <Subject subject={email.subject || say.title} />
        {thread.error ? <ErrorNote message={say.errors.thread} action={{ label: say.retry, onPress: () => void thread.refresh() }} /> : null}
        {open.olderUnread > 0 ? (
          <View style={styles.older}>
            <Button kind="plain" testID="mail-open-older" label={say.thread.expandUnread(open.olderUnread)} onPress={open.openUnread} />
          </View>
        ) : null}
        {messages.length === 1 ? (
          <MessageCard summary={email} expanded>
            {chosenContent}
          </MessageCard>
        ) : (
          messages.map((message) => {
            const chosen = message.id === email.id;
            const expanded = open.ids.has(message.id);
            return (
              <View
                key={message.id}
                collapsable={false}
                onLayout={
                  chosen
                    ? ({ nativeEvent: { layout } }) => {
                        if (placed.current) return;
                        placed.current = true;
                        scroll.current?.scrollTo({ y: Math.max(0, layout.y - space.xl), animated: false });
                      }
                    : undefined
                }
              >
                <MessageCard summary={chosen ? email : message} expanded={expanded} chosen={chosen} onToggle={() => open.toggle(message.id)}>
                  {chosen ? chosenContent : <OtherMessage emailId={message.id} />}
                </MessageCard>
              </View>
            );
          })
        )}
        <QuickReplyOf email={email} onCompose={compose && ((body) => void compose({ kind: "reply", email, all: false, body }))} />
      </KeyboardAwareScrollView>
      <Toolbar handlers={handlers} more={[{ label: say.actions.markUnread, icon: "mail", onSelect: actions.markUnread }]} />
    </View>
  );
}

/** Which messages are open. New messages in the conversation start over with the usual choice. */
function useOpenMessages(messages: readonly Wire.EmailSummary[], chosen: string) {
  const members = messages.map(({ id }) => id).join(" ");
  const start = () => ({ members, ids: openAtFirst(messages, chosen) });
  const [state, setState] = useState(start);
  const current = state.members === members ? state : start();
  if (current !== state) setState(current);
  const set = (ids: ReadonlySet<string>) => setState({ members, ids });
  // What opens at first stays in this count although opening it marks it read.
  const closedUnread = messages.filter(({ id, is_read }) => !is_read && !current.ids.has(id));
  const [offered, setOffered] = useState(true);
  return {
    ids: current.ids,
    olderUnread: offered ? closedUnread.length : 0,
    openUnread() {
      setOffered(false);
      set(new Set([...current.ids, ...closedUnread.map(({ id }) => id)]));
    },
    toggle(id: string) {
      const next = new Set(current.ids);
      if (!next.delete(id)) next.add(id);
      set(next);
    },
  };
}

/** Counts how often the screen came to the front. */
function useVisits(): number {
  const focused = useIsFocused();
  const [visits, setVisits] = useState(0);
  useEffect(() => {
    if (focused) setVisits((before) => before + 1);
  }, [focused]);
  return visits;
}

function QuickReplyOf({ email, onCompose }: { email: Wire.Email; onCompose?: (body: string) => void }) {
  const { source } = useMailStore();
  const { send } = usePorts();
  const notices = useNotices();
  const own = useAccounts().value?.find(({ id }) => id === email.account_id)?.email;

  async function reply(text: string, all: boolean): Promise<boolean> {
    try {
      const context = await source.call("GetReplyContext", email.id);
      const request: Wire.ComposeEmailRequest = {
        account_id: email.account_id,
        ...replyRecipients(email, own, all),
        subject: replySubject(email.subject),
        body_text: text,
        ...replyThreading(context, email.message_id),
      };
      if (send) await send(request);
      else {
        const { status } = await source.call("SendEmail", request);
        // The server may have it: sending again by itself could deliver it twice.
        if (status === "uncertain") notices.fail(say.errors.quickReplyUncertain);
        else notices.say(say.done.replySent);
      }
      return true;
    } catch {
      notices.fail(say.errors.quickReply);
      return false;
    }
  }
  return <QuickReply onCompose={onCompose} onSend={reply} />;
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  list: { width: "100%", maxWidth: CONTENT_WIDTH, alignSelf: "center", gap: 0, paddingBottom: space.xl },
  older: { alignItems: "flex-start" },
  assistant: { alignItems: "flex-start", paddingHorizontal: space.xs },
});
