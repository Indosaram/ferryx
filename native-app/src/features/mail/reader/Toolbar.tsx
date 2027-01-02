import { useNavigation } from "@react-navigation/native";
import { StyleSheet, useWindowDimensions, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { ALL_ACTION_IDS, type ActionId, DEFAULT_TOOLBAR_CONFIG, type ToolbarConfig } from "../../../../../ui/src/mail/app/utils/toolbarConfig";
import { Button, Icon, type IconName, Menu, type MenuAction, MenuButton, Screen, Sheet, space, Text, TOUCH, Touch, useTheme } from "../../../ui";
import { useNotices } from "./Notices";
import type { ReaderNavigation } from "./params";
import { useToolbar } from "./settings";
import { readerWords } from "./words";

const say = readerWords.actions;

/** A phone has no second window, so it has no "pop out". */
export type PhoneAction = Exclude<ActionId, "pop-out">;
const PHONE_ACTIONS = ALL_ACTION_IDS.filter((id): id is PhoneAction => id !== "pop-out");

const ICONS = {
  archive: "archive",
  reply: "reply",
  "reply-ai": "assistant",
  forward: "forwardMail",
  star: "star",
  delete: "delete",
  print: "print",
  pin: "pin",
  snooze: "clock",
  remind: "alarm",
  delegate: "delegate",
  mute: "mute",
} as const satisfies Record<PhoneAction, IconName>;

/** `on`: the action takes back what it did, and says so. */
export type Handler = { run: () => void; on?: boolean; busy?: boolean };
/** An action without a handler is not shown. */
export type Handlers = Partial<Record<PhoneAction, Handler | undefined>>;

const ON: Partial<Record<PhoneAction, string>> = { star: say.unstar, pin: say.unpin, mute: say.unmute };
const labelOf = (id: PhoneAction, on = false) => (on && ON[id]) || say[id];

const MOST = 6;
export const placesFor = (width: number) => Math.min(MOST, Math.floor((width - 2 * space.s) / TOUCH) - 1);

type Place = "primary" | "overflow" | null;
function moved(config: ToolbarConfig, id: ActionId, to: Place, at = Number.POSITIVE_INFINITY): ToolbarConfig {
  const without = (ids: readonly ActionId[]) => ids.filter((other) => other !== id);
  const next = { ...config, primary: without(config.primary), overflow: without(config.overflow) };
  return to === null ? next : { ...next, [to]: [...next[to].slice(0, at), id, ...next[to].slice(at)] };
}

/** The buttons of the open message, where the thumb is. A long press moves or hides one. */
export function Toolbar({ handlers, more: others }: { handlers: Handlers; /** Only in the menu. */ more: readonly MenuAction[] }) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const { width } = useWindowDimensions();
  const navigation = useNavigation<ReaderNavigation>();
  const notices = useNotices();
  const [config, setConfig] = useToolbar();

  const shown = (ids: readonly ActionId[]) => ids.filter((id): id is PhoneAction => id !== "pop-out" && handlers[id] !== undefined);
  const primary = shown(config.primary);
  const places = placesFor(width);
  const visible = primary.slice(0, places);
  const more: MenuAction[] = [...primary.slice(places), ...shown(config.overflow)].map((id) => ({
    label: labelOf(id, handlers[id]?.on),
    icon: ICONS[id],
    destructive: id === "delete",
    disabled: handlers[id]?.busy,
    onSelect: () => handlers[id]?.run(),
  }));
  const customize: MenuAction = { label: say.customize, icon: "settings", onSelect: () => navigation.navigate("MailToolbar") };

  return (
    <View
      testID="mail-toolbar"
      accessibilityRole="toolbar"
      style={[styles.bar, { paddingBottom: insets.bottom, backgroundColor: colors.screen, borderColor: colors.border }]}
    >
      {visible.map((id) => {
        const { run, on = false, busy = false } = handlers[id] as Handler;
        const options: MenuAction[] = [
          { label: say.toMore, onSelect: () => setConfig((now) => moved(now, id, "overflow")) },
          {
            label: say.hide,
            onSelect() {
              const at = config.primary.indexOf(id);
              setConfig((now) => moved(now, id, null));
              notices.say(say.hidden(say[id]), { label: readerWords.done.undo, onPress: () => setConfig((now) => moved(now, id, "primary", at)) });
            },
          },
          customize,
        ];
        return (
          <Menu key={id} actions={options} onLongPress>
            {(open) => (
              <Touch
                testID={`mail-action-${id}`}
                accessibilityLabel={labelOf(id, on)}
                accessibilityState={{ busy, disabled: busy }}
                disabled={busy}
                feedback="dim"
                round
                onPress={run}
                onLongPress={open ?? undefined}
                style={styles.button}
              >
                <Icon name={id === "star" && on ? "starred" : ICONS[id]} size={24} color={busy ? "textTertiary" : id === "star" && on ? "warning" : undefined} />
              </Touch>
            )}
          </Menu>
        );
      })}
      <MenuButton testID="mail-more" label={say.more} actions={[...more, ...others, customize]} />
    </View>
  );
}

export function ToolbarSheet({ navigation }: { navigation: ReaderNavigation }) {
  const words = readerWords.toolbar;
  const { width } = useWindowDimensions();
  const [config, setConfig] = useToolbar();
  const onPhone = (ids: readonly ActionId[]) => ids.filter((id): id is PhoneAction => id !== "pop-out");
  const groups: { place: Place; title: string; ids: readonly PhoneAction[]; footer?: string }[] = [
    { place: "primary", title: words.bar, ids: onPhone(config.primary), footer: words.barFooter(placesFor(width)) },
    { place: "overflow", title: words.menu, ids: onPhone(config.overflow) },
    { place: null, title: words.hidden, ids: PHONE_ACTIONS.filter((id) => !config.primary.includes(id) && !config.overflow.includes(id)) },
  ];
  return (
    <Sheet title={words.title} scrolls onClose={() => navigation.goBack()}>
      <Screen testID="mail-toolbar-sheet">
        {groups.map(({ place, title, ids, footer }) =>
          ids.length === 0 ? null : (
            <View key={title} style={styles.group}>
              <Text variant="caption" color="textSecondary" accessibilityRole="header">
                {title}
              </Text>
              {ids.map((id) => (
                <View key={id} style={styles.line}>
                  <Icon name={ICONS[id]} color="textSecondary" />
                  <Text style={styles.name}>{say[id]}</Text>
                  <MenuButton
                    testID={`mail-place-${id}`}
                    label={readerWords.header.optionsFor(say[id])}
                    actions={groups.map((other) => ({ label: other.title, selected: other.place === place, onSelect: () => setConfig((now) => moved(now, id, other.place)) }))}
                  />
                </View>
              ))}
              {footer ? (
                <Text variant="caption" color="textSecondary">
                  {footer}
                </Text>
              ) : null}
            </View>
          ),
        )}
        <Button kind="plain" label={words.reset} onPress={() => setConfig(({ shortcuts }) => ({ ...DEFAULT_TOOLBAR_CONFIG, shortcuts }))} />
      </Screen>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: "row", justifyContent: "space-evenly", paddingHorizontal: space.s, borderTopWidth: StyleSheet.hairlineWidth },
  button: { width: TOUCH, height: TOUCH, alignItems: "center", justifyContent: "center" },
  group: { paddingHorizontal: space.l, paddingBottom: space.l },
  line: { flexDirection: "row", alignItems: "center", gap: space.m, minHeight: TOUCH },
  name: { flex: 1 },
});
