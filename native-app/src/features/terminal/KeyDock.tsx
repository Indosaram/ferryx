import { useRef, useState } from "react";
import { ScrollView, StyleSheet, View, type ViewStyle } from "react-native";

import { strings } from "../../strings";
import { type MenuAction, MenuButton, space, useTheme } from "../../ui";
import { ArrowPad } from "./ArrowPad";
import { DockKey } from "./DockKey";
import { type Arrow, CHORD_KEYS, LOCK_HOLD_MS, type Modifier, MODIFIERS, type Modifiers, PAGE_KEYS, SWIPED, SYMBOL_KEYS, tapModifier } from "./keys";
import { BUILTIN_KEY_PACKS, CORE_PACK_ID, type CustomKey, type DockConfig, parseKeySequenceInput } from "./shared";

export type DockActions = {
  readonly modifiers: Modifiers;
  readonly onModifiers: (next: Modifiers | ((current: Modifiers) => Modifiers)) => void;
  /** A key that the waiting modifiers change, by the name `encodeKey` knows. */
  readonly onKey: (key: string) => void;
  /** Exactly these characters. */
  readonly onSequence: (sequence: string) => void;
  readonly onInterrupt: () => void;
  readonly onPaste: () => void;
  readonly keyboardOpen: boolean;
  /** Brings the keyboard, or puts it away. */
  readonly onKeyboard: () => void;
};

export type KeyDockProps = DockActions & {
  readonly config: DockConfig;
  readonly onPack: (id: string) => void;
  readonly onCustomize: () => void;
  readonly expanded: boolean;
  readonly onExpanded: (expanded: boolean) => void;
  readonly onMini: () => void;
  readonly line: boolean;
  readonly onLine: (line: boolean) => void;
  /** One row: a text field takes the space. */
  readonly compact: boolean;
  /** What the terminal can do besides its keys. */
  readonly menu: readonly MenuAction[];
};

const ARROWS = [["Left", "arrowLeft"], ["Up", "send"], ["Down", "arrowDown"], ["Right", "arrowRight"]] as const;
/** "Ctrl+Z" as it fits on a key. */
const shortened = (chord: string) => chord.replace("Shift+", "\u21e7").replace("+", "-");

/** The keys a phone's keyboard lacks. */
export function KeyDock(props: KeyDockProps) {
  const { onKey, onInterrupt, keyboardOpen, onKeyboard, config, expanded, onExpanded, line, onLine, compact, menu } = props;
  const say = strings.terminal.dock;
  const [pad, setPad] = useState(false);
  return (
    <View accessibilityRole="toolbar" accessibilityLabel={say.label} style={styles.dock}>
      {expanded ? <Panel {...props} pad={pad} onPad={() => setPad(!pad)} /> : null}
      {config.favorites.length > 0 && (!compact || expanded) ? <CustomKeys testID="favorite-keys" keys={config.favorites} onSequence={props.onSequence} /> : null}
      {expanded && pad ? <ArrowPad onArrow={onKey} /> : null}
      <View style={styles.row}>
        <DockKey label={say.esc} style={styles.fill} onPress={() => onKey("Esc")} />
        <DockKey label={say.tab} style={styles.fill} onPress={() => onKey("Tab")} />
        {MODIFIERS.map((name) => <ModifierKey key={name} name={name} {...props} style={styles.fill} />)}
        <DockKey label={say.interrupt} style={styles.wider} onPress={onInterrupt} />
        <DockKey label={expanded ? say.less : say.more} style={styles.fill} state={expanded ? "on" : "off"} onPress={() => onExpanded(!expanded)} />
        <DockKey label={say.line} style={styles.fill} state={line ? "on" : "off"} onPress={() => onLine(!line)} />
      </View>
      {compact && !expanded ? null : (
        <View style={styles.row}>
          {ARROWS.map(([arrow, icon]) => <ArrowKey key={arrow} arrow={arrow} icon={icon} onKey={onKey} />)}
          <DockKey label={say.backspace} icon="backspace" repeats style={styles.fill} onPress={() => onKey("Backspace")} />
          <DockKey label={say.enter} icon="enter" style={styles.fill} onPress={() => onKey("Enter")} />
          <DockKey label={keyboardOpen ? say.hideKeyboard : strings.terminal.menu.showKeyboard} icon={keyboardOpen ? "hideKeyboard" : "keyboard"} style={styles.fill} onPress={onKeyboard} />
          <MenuButton testID="terminal-options" label={strings.terminal.options} actions={menu} />
        </View>
      )}
    </View>
  );
}

function ArrowKey({ arrow, icon, onKey }: { arrow: Arrow; icon: (typeof ARROWS)[number][1]; onKey: (key: string) => void }) {
  const say = strings.terminal.dock;
  const swiped = SWIPED[arrow];
  return (
    <DockKey
      label={say[arrow.toLowerCase() as Lowercase<Arrow>]}
      icon={icon}
      repeats
      style={styles.fill}
      onPress={() => onKey(arrow)}
      onSwipeUp={{ name: say.swipe[swiped as keyof typeof say.swipe], run: () => onKey(swiped) }}
    />
  );
}

export function ModifierKey({ name, modifiers, onModifiers, style }: Pick<DockActions, "modifiers" | "onModifiers"> & { name: Modifier; style?: ViewStyle }) {
  const tappedAt = useRef(-Infinity);
  const state = modifiers[name];
  const say = strings.terminal.dock;
  return (
    <DockKey
      label={say[name]}
      style={style}
      state={state === "locked" ? "on" : state}
      stateName={state === "locked" ? say.locked : state === "once" ? say.armed : undefined}
      onPress={() => {
        const now = Date.now();
        const elapsed = now - tappedAt.current;
        tappedAt.current = now;
        onModifiers((current) => tapModifier(current, name, elapsed));
      }}
      onHold={{ afterMs: LOCK_HOLD_MS, run: () => onModifiers((current) => ({ ...current, [name]: "locked" })) }}
    />
  );
}

function CustomKeys({ keys, onSequence, testID }: { keys: readonly CustomKey[]; onSequence: (sequence: string) => void; testID: string }) {
  return (
    <ScrollView testID={testID} horizontal keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false} contentContainerStyle={styles.row}>
      {keys.map(({ id, label, sequence }) => <DockKey key={id} label={label} style={styles.custom} onPress={() => onSequence(sequence)} />)}
    </ScrollView>
  );
}

/** What "More" opens. */
function Panel({ config, onPack, onCustomize, onKey, onSequence, onPaste, onMini, pad, onPad }: KeyDockProps & { pad: boolean; onPad: () => void }) {
  const { colors } = useTheme();
  const say = strings.terminal.dock;
  const packs = [...BUILTIN_KEY_PACKS, ...config.customPacks];
  const active = packs.find(({ id }) => id === config.activePackId);
  return (
    <View style={[styles.panel, { borderBottomColor: colors.border }]}>
      <ScrollView horizontal keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false} contentContainerStyle={styles.row}>
        {packs.map(({ id, name }) => <DockKey key={id} label={name} style={styles.custom} state={id === config.activePackId ? "on" : "off"} onPress={() => onPack(id)} />)}
        <DockKey label={say.customize} style={styles.custom} onPress={onCustomize} />
      </ScrollView>
      {active && active.id !== CORE_PACK_ID ? (
        <CustomKeys testID="pack-keys" keys={active.keys} onSequence={onSequence} />
      ) : (
        <View style={styles.grid}>
          {SYMBOL_KEYS.map((key) => <DockKey key={key} label={key} style={styles.cell} onPress={() => onKey(key)} />)}
          {PAGE_KEYS.map((key) => <DockKey key={key} label={key} name={say.swipe[key]} style={styles.cell} onPress={() => onKey(key)} />)}
          {CHORD_KEYS.map((chord) => <DockKey key={chord} label={shortened(chord)} name={chord} style={styles.cell} onPress={() => onSequence(sequenceOf(chord))} />)}
          <DockKey label={say.paste} icon="paste" style={styles.cell} onPress={onPaste} />
          <DockKey label={say.pad} icon="arrowPad" style={styles.cell} state={pad ? "on" : "off"} onPress={onPad} />
          <DockKey label={say.mini} icon="shrink" style={styles.cell} onPress={onMini} />
        </View>
      )}
    </View>
  );
}

function sequenceOf(chord: string): string {
  const parsed = parseKeySequenceInput(chord);
  if (!parsed.ok) throw new Error(parsed.error);
  return parsed.sequence;
}

const GAP = 5;
const styles = StyleSheet.create({
  dock: { padding: space.s - 2, gap: GAP },
  row: { flexDirection: "row", gap: GAP },
  fill: { flex: 1 },
  wider: { flex: 1.25 },
  custom: { minWidth: 56, paddingHorizontal: space.m },
  panel: { gap: GAP, paddingBottom: space.s, borderBottomWidth: StyleSheet.hairlineWidth },
  grid: { flexDirection: "row", flexWrap: "wrap", gap: GAP },
  cell: { flexGrow: 1, flexBasis: 46 },
});
