import * as Clipboard from "expo-clipboard";
import { useState } from "react";
import { Linking, StyleSheet, View } from "react-native";

import { MessageView } from "../../../../modules/ferryx-mail-webview";
import type { Wire } from "../data";
import { Button, Icon, Loading, type MenuAction, MenuButton, space, Text, useTheme } from "../../../ui";
import { linkTarget } from "./message";
import { useNotices } from "./Notices";
import { usePorts } from "./ports";
import { useBody } from "./useBody";
import type { useTranslation } from "./useTranslation";
import { readerWords } from "./words";

const say = readerWords.body;
const MIN_HEIGHT = 100;
const MAX_HEIGHT = 50_000;

export type BodyViewProps = {
  email: Wire.Email;
  /** Takes the place of the body. */
  decrypted?: string | null;
  translation?: ReturnType<typeof useTranslation>;
};

/** The text of one message. */
export function BodyView({ email, decrypted = null, translation }: BodyViewProps) {
  const shown = translation?.original ? null : (translation?.shown ?? null);
  const plain = email.body_text || email.snippet;
  if (decrypted !== null) return <PlainBody text={decrypted} />;
  if (!email.body_html) return <PlainBody text={shown?.segments[0] ?? plain} />;
  return <HtmlBody key={email.id} email={email} html={email.body_html} plain={plain} segments={shown?.segments} translation={translation} />;
}

function PlainBody({ text }: { text: string }) {
  return (
    <Text testID="mail-plain-body" selectable style={styles.plain}>
      {text}
    </Text>
  );
}

type HtmlBodyProps = Pick<BodyViewProps, "translation"> & { email: Wire.Email; html: string; plain: string; segments: readonly string[] | undefined };

function HtmlBody({ email, html, plain, segments, translation }: HtmlBodyProps) {
  const { scheme } = useTheme();
  const [dark, setDark] = useState(scheme === "dark");
  // Never remembered: pictures of another message, or of this one next time, are asked for again.
  const [pictures, setPictures] = useState(false);
  const [height, setHeight] = useState(MIN_HEIGHT);
  const [broken, setBroken] = useState(false);
  const onLink = useLinks(email.account_id);
  const body = useBody(html, { dark, pictures, translation: segments });

  if (broken || body.state === "failed") {
    return (
      <View style={styles.body}>
        <Note text={plain ? say.plainOnly : say.noPlain} />
        {plain ? <PlainBody text={plain} /> : null}
      </View>
    );
  }
  if (body.state === "preparing") return <Loading inline label={say.preparing} />;

  const { html: page, blockedCount, trackersBlocked, trackerDomains } = body.page;
  const view: MenuAction[] = [
    { label: say.dark, selected: dark, onSelect: () => setDark(!dark) },
    { label: !pictures && blockedCount > 0 ? say.picturesBlocked(blockedCount) : say.pictures, selected: pictures || blockedCount === 0, onSelect: () => setPictures(!pictures) },
  ];
  if (translation?.shown) view.push({ label: say.translation, selected: !translation.original, onSelect: () => translation.showOriginal(!translation.original) });

  return (
    <View style={styles.body}>
      <View style={styles.bar}>
        <View style={styles.facts}>
          {trackersBlocked > 0 ? <Note text={say.trackers(trackersBlocked, trackerDomains)} /> : null}
          {!pictures && blockedCount > 0 ? <Note text={say.picturesNotice(blockedCount)} /> : null}
        </View>
        <MenuButton testID="mail-view" icon="view" label={say.view} actions={view} />
      </View>
      {!pictures && blockedCount > 0 ? <Button kind="plain" testID="mail-show-pictures" label={say.pictures} onPress={() => setPictures(true)} /> : null}
      <MessageView
        testID="mail-html-body"
        style={{ height: Math.min(MAX_HEIGHT, Math.max(MIN_HEIGHT, height)) }}
        page={{ id: email.id, html: page, pictures }}
        onHeight={({ nativeEvent }) => nativeEvent.id === email.id && setHeight(nativeEvent.height)}
        onLink={({ nativeEvent }) => nativeEvent.id === email.id && onLink(nativeEvent.url)}
        onFailed={({ nativeEvent }) => nativeEvent.id === email.id && setBroken(true)}
      />
    </View>
  );
}

const Note = ({ text }: { text: string }) => (
  <View style={styles.note}>
    <Icon name="info" size={16} color="textSecondary" />
    <Text variant="caption" color="textSecondary" style={styles.noteText}>
      {text}
    </Text>
  </View>
);

function useLinks(accountId: string) {
  const notices = useNotices();
  const { compose } = usePorts();
  return async (href: string) => {
    const target = linkTarget(href);
    if (!target) return;
    try {
      if (target.kind === "insecure") {
        notices.say(say.insecureLink, {
          label: say.copyLink,
          onPress: () => void Clipboard.setStringAsync(target.url).then(() => notices.say(say.linkCopied)),
        });
      } else if (target.kind === "open") await Linking.openURL(target.url);
      else if (compose) await compose({ kind: "new", accountId, to: target.address });
      else await Linking.openURL(`mailto:${encodeURIComponent(target.address)}`);
    } catch {
      notices.fail(readerWords.errors.link);
    }
  };
}

const styles = StyleSheet.create({
  plain: { paddingHorizontal: space.l, paddingVertical: space.s },
  body: { gap: space.xs },
  bar: { flexDirection: "row", alignItems: "center", paddingLeft: space.l, paddingRight: space.xs },
  facts: { flex: 1, gap: space.xs },
  note: { flexDirection: "row", alignItems: "flex-start", gap: space.s },
  noteText: { flex: 1 },
});
