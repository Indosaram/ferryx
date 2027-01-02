import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useRef, useState } from "react";
import { Alert, ScrollView, StyleSheet, View } from "react-native";
import { KeyboardAvoidingView, useKeyboardState } from "react-native-keyboard-controller";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { ConnectionStrip } from "../../connection/ConnectionStrip";
import { strings } from "../../strings";
import { Button, type HeaderAction, headerActions, Loading, space } from "../../ui";
import { useComputer } from "../preview/computer";
import { HandoffCards, type HandoffDeed } from "./HandoffCards";
import { hostRequest } from "./host";
import { NewTabForm } from "./NewTabForm";
import { PageView } from "./PageView";
import { closeHeadlessTab, isHeadlessBrowserId, type Tab } from "./reference";
import { refusalOf } from "./refusals";
import type { BrowserParams } from "./screens";
import { useBrowserTabs } from "./useBrowserTabs";
import { useHandoffs } from "./useHandoffs";

const say = strings.browser;
const NEW = "new";
const nameOf = ({ title, url }: Tab) => title?.trim() || url?.replace(/^https?:\/\//, "") || say.untitled;

/** The browser of a computer: its open tabs, one of them live, and a way to open another. */
export function BrowserScreen({ route, navigation }: NativeStackScreenProps<BrowserParams, "Browser">) {
  const { computer: target, place, browserId, deed } = route.params;
  const computer = useComputer(target);
  const { tabs, capabilities, failed, reload, add, remove } = useBrowserTabs(computer, place);
  const handoffs = useHandoffs(computer, tabs ?? [], capabilities);
  const [chosen, setChosen] = useState<string | null>(browserId ?? null);
  const { bottom } = useSafeAreaInsets();
  // The keyboard leaves room for the page and the field only.
  const typing = useKeyboardState((keyboard) => keyboard.isVisible);

  const open = tabs?.find((tab) => tab.browserId === chosen) ?? (chosen === NEW ? undefined : tabs?.[0]);
  // A handoff can name a tab that is newer than the list.
  const choose = useCallback(
    (id: string) => {
      setChosen(id);
      if (id !== NEW && !tabs?.some((tab) => tab.browserId === id)) reload();
    },
    [tabs, reload],
  );
  const { answer } = handoffs;
  const act = useCallback(({ requestId, browserId: tab, act: what }: HandoffDeed) => (what === "open" ? choose(tab) : answer(requestId, what)), [choose, answer]);
  const acted = useRef<HandoffDeed | null>(null);
  useEffect(() => {
    if (!deed || deed === acted.current) return;
    acted.current = deed;
    act(deed);
  }, [deed, act]);
  const onOpened = useCallback(
    (tab: Tab) => {
      add(tab);
      setChosen(tab.browserId);
    },
    [add],
  );
  const onTitle = useCallback((title: string) => navigation.setOptions({ title }), [navigation]);
  const onActions = useCallback((actions: HeaderAction[]) => navigation.setOptions(headerActions(actions)), [navigation]);
  const openId = open?.browserId;
  useEffect(() => {
    if (openId === undefined) navigation.setOptions({ title: say.title, ...headerActions([]) });
  }, [navigation, openId]);
  const { send } = computer;
  const close = useCallback(() => {
    if (openId === undefined) return;
    closeHeadlessTab(hostRequest(send), openId).then(
      () => {
        remove(openId);
        setChosen(null);
      },
      (error: unknown) => {
        const { message } = refusalOf(error);
        Alert.alert(say.notClosed, message);
      },
    );
  }, [send, openId, remove]);

  return (
    <KeyboardAvoidingView testID="browser" behavior="padding" automaticOffset style={styles.screen}>
      {/* The bottom padding of the view above belongs to the keyboard: it replaces one given here. */}
      <View testID="browser-body" style={[styles.screen, { paddingBottom: typing ? 0 : bottom }]}>
        <ConnectionStrip link={computer.link} target={target} onSignIn={navigation.popToTop} />
        {typing ? null : <HandoffCards handoffs={handoffs} open={openId ?? null} onAct={act} onMore={() => navigation.navigate("BrowserHandoffs", { pending: handoffs.pending, open: openId ?? null })} />}
        {!typing && tabs && tabs.length > 0 ? (
          <ScrollView horizontal testID="browser-tabs" accessibilityRole="tablist" showsHorizontalScrollIndicator={false} style={styles.tabs} contentContainerStyle={styles.tabRow}>
            {tabs.map((tab) => (
              <Button key={tab.browserId} testID={`tab-${tab.browserId}`} kind={tab.browserId === openId ? "secondary" : "plain"} label={nameOf(tab)} onPress={() => choose(tab.browserId)} />
            ))}
            <Button testID="tab-new" icon="add" kind={openId === undefined ? "secondary" : "plain"} label={say.newTab} onPress={() => choose(NEW)} />
          </ScrollView>
        ) : null}
        {tabs === null ? (
          computer.live ? <Loading label={say.listing} /> : null
        ) : open ? (
          <PageView key={open.browserId} computer={computer} tab={open} onTitle={onTitle} onActions={onActions} closeTab={isHeadlessBrowserId(open.browserId) ? close : undefined} />
        ) : (
          <NewTabForm computer={computer} listFailed={failed} onOpened={onOpened} onCheckAgain={reload} onLeave={navigation.goBack} />
        )}
      </View>
    </KeyboardAvoidingView>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  tabs: { flexGrow: 0 },
  tabRow: { gap: space.s, paddingHorizontal: space.l, paddingVertical: space.xs },
});
