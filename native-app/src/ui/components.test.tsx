import { act, fireEvent, render as renderNative, screen } from "@testing-library/react-native";
import { notificationAsync } from "expo-haptics";
import type { ReactElement } from "react";
import { Dimensions, Keyboard, Platform, StyleSheet } from "react-native";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { Button, createMemoryThemeStorage, createMemoryThemeStorage as mockThemes, ErrorNote, haptic, Loading, QuestionCard, Row, RowGroup, Sheet, SwitchRow, Text, TextField, ThemeProvider } from ".";
import { App } from "../App";
import { phoneData as mockData } from "../start/testing";
import { type PageName, pages } from "./gallery/pages";
import { keepWords } from "./keepWords";

jest.mock("expo-haptics", () => ({
  ...jest.requireActual("expo-haptics"),
  impactAsync: jest.fn(),
  notificationAsync: jest.fn(),
  selectionAsync: jest.fn(),
}));

jest.mock("../start/startPhone", () => ({
  startPhone: async () => ({ state: "ready", phone: { data: mockData(), themes: mockThemes(), notices: [] } }),
}));
jest.mock("expo-constants", () => ({ __esModule: true, default: { expoConfig: { extra: { internal: true } } } }));

const render = (element: ReactElement) => renderNative(<ThemeProvider storage={createMemoryThemeStorage()}>{element}</ThemeProvider>);

describe("Korean line breaks", () => {
  const J = "\u2060";

  test("nothing can break inside a word, and spaces still can", () => {
    expect(keepWords("작업 3개가")).toBe(`작${J}업 3${J}개${J}가`);
    expect(keepWords("README를 (PDF)을")).toBe(`README${J}를 (PDF)${J}을`);
  });

  test("a decomposed file name keeps its syllables", () => {
    expect(keepWords("한글".normalize("NFD"))).toBe(`한${J}글`);
  });

  test("other text is untouched", () => {
    expect(keepWords("Fix login (2)")).toBe("Fix login (2)");
  });

  test("Android joins the pieces of a word but still reads and copies the plain text", async () => {
    const platform = jest.replaceProperty(Platform, "OS", "android");
    await render(
      <>
        <Text>{3}개 남음</Text>
        <Text selectable>복사할 글</Text>
      </>,
    );
    expect(screen.getByText(`3${J}개 남${J}음`)).toHaveProp("accessibilityLabel", "3개 남음");
    expect(screen.getByText("복사할 글")).toBeOnTheScreen();
    platform.restore();
  });
});

test("a busy button keeps its name and takes no press", async () => {
  const onPress = jest.fn();
  await render(<Button label="Connect" busy onPress={onPress} />);
  const button = screen.getByRole("button", { name: "Connect", busy: true });
  expect(button).toBeDisabled();
  await fireEvent.press(button);
  expect(onPress).not.toHaveBeenCalled();
});

test("a sheet is never taller than the screen; what has no room scrolls", async () => {
  await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <Sheet title="Delete?" onClose={() => undefined}>
        <Button testID="cancel" label="Cancel" onPress={() => undefined} />
      </Sheet>
    </SafeAreaProvider>,
  );
  const body = screen.getByTestId("sheet-body");
  expect(body).toContainElement(screen.getByTestId("cancel"));
  // As tall as its content, and the only part that gives way.
  expect(StyleSheet.flatten(body.props.style)).toMatchObject({ flexGrow: 0, flexShrink: 1 });
  expect(StyleSheet.flatten(body.parent?.props.style).maxHeight).toBeLessThan(Dimensions.get("window").height);
});

test("the last button of a sheet as tall as the iPhone's screen ends above the home indicator", async () => {
  const insets = { top: 62, left: 0, right: 0, bottom: 34 };
  await render(
    <SafeAreaProvider initialMetrics={{ insets, frame: { x: 0, y: 0, width: 402, height: 874 } }}>
      <Sheet title="Delete?" onClose={() => undefined}>
        <Button label="Cancel" onPress={() => undefined} />
      </Sheet>
    </SafeAreaProvider>,
  );
  const end = () => StyleSheet.flatten(screen.getByTestId("sheet-body").props.contentContainerStyle)?.paddingBottom ?? 0;
  await fireEvent(screen.getByTestId("sheet-body"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 402, height: 700 } } });
  await fireEvent(screen.getByTestId("sheet-body"), "contentSizeChange", 402, 700);
  expect(end()).toBe(0);
  await fireEvent(screen.getByTestId("sheet-body"), "contentSizeChange", 402, 760);
  expect(end()).toBeGreaterThan(insets.bottom);
  // The room for the indicator does not count as content: once that fits again, it goes.
  await fireEvent(screen.getByTestId("sheet-body"), "contentSizeChange", 402, 690 + end());
  expect(end()).toBe(0);
});

test("an iPhone sheet too tall for the room above the keyboard scrolls its field into view", async () => {
  await render(
    <SafeAreaProvider initialMetrics={{ insets: { top: 47, left: 0, right: 0, bottom: 34 }, frame: { x: 0, y: 0, width: 390, height: 844 } }}>
      <Sheet title="Delete?" onClose={() => undefined}>
        <Button label="Cancel" onPress={() => undefined} />
      </Sheet>
    </SafeAreaProvider>,
  );
  const body = () => screen.getByTestId("sheet-body");
  const laidOut = async (height: number) => fireEvent(body().parent!, "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 390, height } } });
  const screenHeight = Dimensions.get("window").height;
  await laidOut(screenHeight * 0.4);
  expect(body()).toHaveProp("automaticallyAdjustKeyboardInsets", false);
  await laidOut(screenHeight * 0.6);
  expect(body()).toHaveProp("automaticallyAdjustKeyboardInsets", true);
});

test("a field for a code opens Latin letters on a phone that writes Korean", async () => {
  await render(<TextField testID="code" label="Code" code />);
  expect(screen.getByTestId("code")).toHaveProp("keyboardType", "ascii-capable");
  await render(<TextField testID="theme" label="Theme" code multiline />);
  expect(screen.getByTestId("theme").props.keyboardType).toBeUndefined();
  // Android shows what is typed on that keyboard.
  await render(<TextField testID="token" label="Token" code secureTextEntry />);
  expect(screen.getByTestId("token").props.keyboardType).toBeUndefined();
});

test("Android's keyboard leaves the field of a tall sheet room to scroll into view", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "android");
  const keyboard = new Map<string, (event: unknown) => void>();
  jest.spyOn(Keyboard, "addListener").mockImplementation((name, listener) => {
    keyboard.set(name, listener as (event: unknown) => void);
    return { remove: () => keyboard.delete(name) } as ReturnType<typeof Keyboard.addListener>;
  });
  const insets = { top: 27, left: 0, right: 0, bottom: 40 };
  await render(
    <SafeAreaProvider initialMetrics={{ insets, frame: { x: 0, y: 0, width: 320, height: 711 } }}>
      <Sheet title="Delete?" onClose={() => undefined}>
        <Button label="Cancel" onPress={() => undefined} />
      </Sheet>
    </SafeAreaProvider>,
  );
  const outer = () => screen.getByTestId("sheet-body").parent!;
  const style = () => StyleSheet.flatten(outer().props.style);
  const laidOut = async (height: number) => fireEvent(outer(), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 320, height } } });
  const closed = style();
  // As tall as it gets: nothing is left to lift, so the whole keyboard is taken from the body.
  await laidOut(closed.maxHeight);
  await act(async () => keyboard.get("keyboardDidShow")?.({ endCoordinates: { height: 250 } }));
  expect(style()).toMatchObject({ height: closed.maxHeight, paddingBottom: 250 + insets.bottom });
  await act(async () => keyboard.get("keyboardDidHide")?.({}));
  expect(style()).toEqual(closed);
  // A short sheet is lifted as a whole.
  await laidOut(300);
  await act(async () => keyboard.get("keyboardDidShow")?.({ endCoordinates: { height: 250 } }));
  expect(style()).toEqual(closed);
  platform.restore();
});

test("a sheet that opens while Android's keyboard is up gives way to it, too", async () => {
  const platform = jest.replaceProperty(Platform, "OS", "android");
  const metrics = jest.spyOn(Keyboard, "metrics").mockReturnValue({ screenX: 0, screenY: 461, width: 320, height: 250 });
  await render(
    <SafeAreaProvider initialMetrics={{ insets: { top: 27, left: 0, right: 0, bottom: 40 }, frame: { x: 0, y: 0, width: 320, height: 711 } }}>
      <Sheet title="Delete?" onClose={() => undefined}>
        <Button label="Cancel" onPress={() => undefined} />
      </Sheet>
    </SafeAreaProvider>,
  );
  const outer = () => screen.getByTestId("sheet-body").parent!;
  const { maxHeight } = StyleSheet.flatten(outer().props.style);
  await fireEvent(outer(), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 320, height: maxHeight } } });
  expect(StyleSheet.flatten(outer().props.style)).toMatchObject({ paddingBottom: 290 });
  metrics.mockRestore();
  platform.restore();
});

test("a question takes one answer", async () => {
  const onAnswer = jest.fn();
  const question = { question: "계속할까요?", choices: ["예", "아니요"], recommended: 0, onAnswer };
  await render(<QuestionCard {...question} />);
  expect(screen.getByRole("button", { name: "예, recommended" })).toBeEnabled();
  await fireEvent.press(screen.getByRole("button", { name: "아니요" }));
  expect(onAnswer).toHaveBeenCalledWith(1);

  await render(<QuestionCard {...question} answer={{ choice: 1, state: "sending" }} />);
  expect(screen.getByRole("button", { name: "아니요", busy: true, selected: true })).toBeDisabled();
  await fireEvent.press(screen.getByRole("button", { name: "예, recommended" }));
  expect(onAnswer).toHaveBeenCalledTimes(1);
});

test("a switch row is one switch that says its state", async () => {
  const onChange = jest.fn();
  await render(<SwitchRow title="Alerts" detail="On the lock screen" on onChange={onChange} />);
  await fireEvent.press(screen.getByRole("switch", { name: "Alerts, On the lock screen", checked: true }));
  expect(onChange).toHaveBeenCalledWith(false);
});

test("a choice says which row is chosen", async () => {
  await render(
    <RowGroup title="Network">
      <Row title="Always" selected onPress={jest.fn()} />
      <Row title="Never" selected={false} onPress={jest.fn()} />
    </RowGroup>,
  );
  expect(screen.getByRole("radio", { name: /Always/, checked: true })).toBeOnTheScreen();
  expect(screen.getByRole("radio", { name: /Never/, checked: false })).toBeOnTheScreen();
});

test("a field is named by its label and explains its error", async () => {
  await render(<TextField label="Pairing code" help="8 digits" error="This code is too short." />);
  expect(screen.getByLabelText("Pairing code")).toHaveProp("accessibilityHint", "This code is too short.");
  expect(screen.queryByText("8 digits")).toBeNull();
});

test("a slow load says so and offers one retry", async () => {
  const onRetry = jest.fn();
  await render(<Loading label="Loading sessions" slow={{ message: "Still loading.", onRetry }} />);
  expect(screen.getByRole("progressbar", { name: "Loading sessions" })).toBeOnTheScreen();
  await fireEvent.press(screen.getByRole("button", { name: "Try again" }));
  expect(onRetry).toHaveBeenCalledTimes(1);
});

test("an error is an alert with one action", async () => {
  const onPress = jest.fn();
  await render(<ErrorNote message="Not sent." action={{ label: "Send again", onPress }} />);
  expect(screen.getByRole("alert")).toHaveTextContent("Not sent.");
  await fireEvent.press(screen.getByRole("button", { name: "Send again" }));
  expect(onPress).toHaveBeenCalledTimes(1);
});

test("a failure is felt as the platform's error", () => {
  haptic("error");
  expect(notificationAsync).toHaveBeenCalledWith("error");
});

test.each(Object.keys(pages) as PageName[])("the gallery shows the %s page", async page => {
  await renderNative(<App />);
  await act(async () => undefined);
  await fireEvent.press(screen.getByTestId("open-build-info"));
  await fireEvent.press(screen.getByTestId("open-gallery"));
  await fireEvent.press(await screen.findByTestId(`page-${page}`));
  expect(screen.getByTestId(page === "list" ? "list" : `content-${page}`)).toBeOnTheScreen();
});
