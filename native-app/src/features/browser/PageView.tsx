import { type ReactNode, useLayoutEffect, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, EmptyState, ErrorNote, haptic, type HeaderAction, IconButton, Loading, space, Status, Text, useTheme } from "../../ui";
import type { Computer } from "../preview/computer";
import { AddressBar } from "./AddressBar";
import { ToolsPanel, TypePanel } from "./InputPanels";
import { PageSurface } from "./PageSurface";
import type { DriverState, Tab } from "./reference";
import { type Control, useBrowserControl, useBrowserStream } from "./useBrowserControl";

const say = strings.browser;

export type PageViewProps = { computer: Computer; tab: Tab; onTitle: (title: string) => void; onActions: (actions: HeaderAction[]) => void; closeTab?: () => void };

/** One tab of the computer's browser: its picture, and input to it. */
export function PageView({ computer, tab, onTitle, onActions, closeTab }: PageViewProps) {
  const { colors } = useTheme();
  const { state, shown, reconnect } = useBrowserStream(computer.live, tab.browserId);
  const control = useBrowserControl(state, tab.browserId);
  const [panel, setPanel] = useState<"type" | "tools" | null>(null);
  const [tapping, setTapping] = useState(true);
  const [fit, setFit] = useState(0);
  const [zoomed, setZoomed] = useState(false);
  const { page, status } = state;
  const title = page?.title?.trim() || tab.title?.trim() || page?.url || tab.url || say.title;
  const { driverState, release, claim } = control;
  const driving = driverState === "driving";

  useLayoutEffect(() => onTitle(title), [onTitle, title]);
  useLayoutEffect(() => {
    const menu = [
      driving ? { label: say.release, onSelect: release } : { label: say.takeControl, onSelect: claim },
      { label: say.fitPage, icon: "fit" as const, onSelect: () => setFit((count) => count + 1), disabled: !zoomed },
      ...(closeTab ? [{ label: say.closeTab, icon: "close" as const, destructive: true, onSelect: closeTab }] : []),
    ];
    onActions([{ icon: "more", label: say.more, menu }]);
  }, [onActions, driving, release, claim, zoomed, closeTab]);

  const toggle = (which: "type" | "tools") => setPanel((open) => (open === which ? null : which));
  const closed = status === "closed";
  return (
    <>
      <AddressBar url={page?.url ?? tab.url ?? ""} disabled={closed || !state.subscriptionId} onGo={control.navigate} onStep={control.go} />
      <View style={styles.page}>
        <PageSurface
          frame={state.frame}
          title={title}
          fit={fit}
          onZoomed={setZoomed}
          onShown={shown}
          onTap={(at) => {
            if (!tapping) return;
            if (!at) return control.refuse("LETTERBOX_MARGIN");
            haptic("select");
            control.click(at);
          }}
          onScrollStart={control.scrollStart}
          onScroll={control.scroll}
        />
        {closed || state.frame ? null : (
          <View pointerEvents="none" style={styles.over}>
            {computer.live && status !== "paused" ? <Loading label={say.opening} /> : null}
          </View>
        )}
      </View>
      {closed ? <Strip><ErrorNote message={say.ended} action={{ label: say.reconnect, onPress: reconnect }} /></Strip> : null}
      {status === "paused" ? <Paused hidden={page?.pauseReason === "hidden"} canShow={control.supports("show")} onShow={control.show} /> : null}
      <ControlNotice driverState={driverState} onClaim={claim} />
      {control.refused ? <Refused control={control} /> : null}
      <View style={[styles.bar, { borderColor: colors.border }]}>
        <View style={styles.status}>
          <Status kind={driving ? "working" : "waiting"} label={say.driver[driverState]} />
        </View>
        {zoomed ? <IconButton testID="fit-page" icon="fit" label={say.fitPage} onPress={() => setFit((count) => count + 1)} /> : null}
        <IconButton testID="type-toggle" icon="keyboard" label={panel === "type" ? say.closeType : say.typeText} disabled={closed} color={panel === "type" ? "link" : undefined} onPress={() => toggle("type")} />
        <IconButton testID="tools-toggle" icon="tools" label={panel === "tools" ? say.closeTools : say.tools} disabled={closed} color={panel === "tools" ? "link" : undefined} onPress={() => toggle("tools")} />
        {driving ? (
          <Button testID="release" kind="plain" label={say.release} onPress={release} />
        ) : driverState === "viewing" ? (
          <Button testID="take-control" label={say.takeControl} disabled={!state.subscriptionId} onPress={claim} />
        ) : null}
      </View>
      {panel === "type" && !closed ? <TypePanel control={control} /> : null}
      {panel === "tools" && !closed ? <ToolsPanel control={control} tapping={tapping} onTapping={setTapping} /> : null}
    </>
  );
}

const Strip = ({ children }: { children: ReactNode }) => <View style={styles.strip}>{children}</View>;

function Paused({ hidden, canShow, onShow }: { hidden: boolean; canShow: boolean; onShow: () => void }) {
  if (!hidden) return <EmptyState title={say.paused} />;
  return (
    <Strip>
      <Text testID="page-hidden" color="textSecondary">
        {say.hidden}
      </Text>
      {canShow ? <Button testID="show-on-computer" label={say.showOnComputer} onPress={onShow} /> : null}
    </Strip>
  );
}

/** Control that is with somebody else is only taken on purpose. */
function ControlNotice({ driverState, onClaim }: { driverState: DriverState; onClaim: () => void }) {
  const [dismissed, setDismissed] = useState<DriverState | null>(null);
  if (dismissed !== null && dismissed !== driverState) setDismissed(null);
  if ((driverState !== "occupied" && driverState !== "revoked") || dismissed === driverState) return null;
  const occupied = driverState === "occupied";
  return (
    <Strip>
      <Text testID="control-notice">{occupied ? say.occupied : say.revoked}</Text>
      <View style={styles.choices}>
        <Button testID="take-anyway" label={occupied ? say.takeAnyway : say.takeControl} onPress={onClaim} />
        {occupied ? <Button testID="keep-watching" kind="plain" label={say.cancel} onPress={() => setDismissed("occupied")} /> : null}
      </View>
    </Strip>
  );
}

function Refused({ control: { refused, dismiss } }: { control: Control }) {
  if (!refused) return null;
  return (
    <Strip>
      <View testID="refused">
        <ErrorNote message={refused.remedy ? `${refused.message} ${refused.remedy}` : refused.message} action={{ label: say.dismiss, onPress: dismiss }} />
      </View>
      <Text variant="caption" color="textSecondary" selectable>
        {refused.code}
      </Text>
    </Strip>
  );
}

const styles = StyleSheet.create({
  page: { flex: 1, marginTop: space.xs },
  over: { ...StyleSheet.absoluteFill, justifyContent: "center" },
  strip: { paddingHorizontal: space.l, paddingVertical: space.s, gap: space.s },
  choices: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
  bar: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", paddingLeft: space.l, paddingRight: space.s, paddingVertical: space.xs, borderTopWidth: StyleSheet.hairlineWidth },
  status: { flexGrow: 1 },
});
