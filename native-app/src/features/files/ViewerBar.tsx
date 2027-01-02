import type { ReactNode } from "react";
import { StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../strings";
import { Button, IconButton, Menu, space, Text, Touch, TOUCH, useTheme } from "../../ui";
import type { PageCommand, PageDocument } from "./protocol";
import { speedMenu } from "./viewerMenu";
import type { ViewerAction, ViewerState } from "./viewerState";

export type ViewerBarProps = {
  document: PageDocument;
  state: ViewerState;
  act: (action: ViewerAction) => void;
  run: (command: PageCommand) => void;
  onPickPage: () => void;
};

/** The controls a thumb needs while looking at a file. */
export function ViewerBar({ document, state, act, run, onPickPage }: ViewerBarProps) {
  const say = strings.files;
  const zoom = (fit: string) => (
    <>
      <IconButton testID="zoom-out" icon="zoomOut" label={say.zoomOut} onPress={() => run({ do: "zoom", to: "out" })} />
      <IconButton testID="zoom-in" icon="zoomIn" label={say.zoomIn} onPress={() => run({ do: "zoom", to: "in" })} />
      <IconButton testID="zoom-fit" icon="fit" label={fit} onPress={() => run({ do: "zoom", to: "fit" })} />
      <IconButton testID="rotate" icon="rotate" label={say.rotate} onPress={() => run({ do: "rotate" })} />
    </>
  );
  switch (document.kind) {
    case "image":
      return <Bar>{zoom(say.fit)}</Bar>;
    case "pdf": {
      const { number, count } = state.pages ?? { number: 0, count: 0 };
      return (
        <Bar>
          <IconButton testID="page-previous" icon="collapse" label={say.previousPage} disabled={number <= 1} onPress={() => run({ do: "page", number: number - 1 })} />
          <Touch testID="page-pick" accessibilityLabel={say.goToPage} accessibilityValue={{ text: say.page(number, count) }} onPress={onPickPage} style={styles.pick}>
            <Text variant="secondary">{say.page(number, count)}</Text>
          </Touch>
          <IconButton testID="page-next" icon="expand" label={say.nextPage} disabled={number >= count} onPress={() => run({ do: "page", number: number + 1 })} />
          {zoom(say.fitWidth)}
        </Bar>
      );
    }
    case "audio":
    case "video":
      return (
        <Bar>
          <Menu
            actions={speedMenu(state.speed, (rate) => {
              run({ do: "speed", rate });
              act({ type: "speed", rate });
            })}
          >
            {(open) => (
              <Touch testID="speed" accessibilityLabel={say.speedLabel} accessibilityValue={{ text: say.speed(state.speed) }} onPress={open ?? undefined} style={styles.pick}>
                <Text variant="secondary">{say.speed(state.speed)}</Text>
              </Touch>
            )}
          </Menu>
          <Touch
            testID="loop"
            accessibilityRole="switch"
            accessibilityLabel={say.loop}
            accessibilityState={{ checked: state.loop }}
            onPress={() => {
              run({ do: "loop", on: !state.loop });
              act({ type: "toggle", name: "loop" });
            }}
            style={styles.pick}
          >
            <Text variant="secondary" color={state.loop ? "link" : "textSecondary"}>
              {say.loop}
            </Text>
          </Touch>
          {document.kind === "video" ? <IconButton testID="fullscreen" icon="fullscreen" label={say.fullScreen} onPress={() => run({ do: "fullscreen" })} /> : null}
        </Bar>
      );
    case "csv": {
      if (!state.rows || state.rows.shown >= state.rows.total || state.raw) return null;
      const { shown, total } = state.rows;
      return (
        <Bar>
          <Text variant="caption" color="textSecondary" style={styles.rows}>
            {say.rows(shown.toLocaleString(), total.toLocaleString())}
          </Text>
          <Button testID="all-rows" kind="plain" label={say.showAllRows} onPress={() => run({ do: "allRows" })} />
        </Bar>
      );
    }
    case "text":
    case "markdown":
    case "html":
    case "notebook":
      return null;
  }
}

function Bar({ children }: { children: ReactNode }) {
  const { colors } = useTheme();
  const { bottom } = useSafeAreaInsets();
  return (
    <View testID="viewer-bar" accessibilityRole="toolbar" style={[styles.bar, { paddingBottom: bottom, borderColor: colors.border, backgroundColor: colors.surface }]}>
      {children}
    </View>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", justifyContent: "center", paddingHorizontal: space.s, borderTopWidth: StyleSheet.hairlineWidth },
  pick: { minHeight: TOUCH, minWidth: TOUCH, paddingHorizontal: space.m, alignItems: "center", justifyContent: "center" },
  rows: { flexShrink: 1 },
});
