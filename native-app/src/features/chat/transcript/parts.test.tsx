import { act, fireEvent, render, screen } from "@testing-library/react-native";
import type { ReactNode } from "react";

import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { webViews } from "../../testing/webview";
import { ActionsContext, type ChatActions } from "./context";
import { ToolBody } from "./parts/Work";
import { PictureViewer } from "./PictureViewer";
import type { HostImage } from "./requests";
import type { PayloadResult, ToolPart } from "./shared";
import { MermaidBlock } from "./web/MermaidBlock";

const say = strings.chat;
const storage = createMemoryThemeStorage();
const withActions = (actions: Partial<ChatActions>, child: ReactNode) => (
  <SafeAreaProvider initialMetrics={initialWindowMetrics}>
    <ThemeProvider storage={storage}>
      <ActionsContext value={{ folds: new Map(), ...actions } as ChatActions}>{child}</ActionsContext>
    </ThemeProvider>
  </SafeAreaProvider>
);
beforeEach(() => void (webViews.length = 0));

describe("a picture", () => {
  const PICTURE = { ref: { ref: "i1" } as never, preview: null };
  const IMAGE: HostImage = { uri: "data:image/png;base64,AA==", mediaType: "image/png", base64: "AA==", thumbnail: false };
  const viewer = (loadImage: ChatActions["loadImage"]) => withActions({ loadImage }, <PictureViewer picture={PICTURE} onClose={() => {}} />);

  it("says that it cannot come while the computer is away, and is shown when it is back", async () => {
    await render(viewer(null));
    screen.getByText(say.image.failed);
    await screen.rerender(viewer(async () => IMAGE));
    expect(screen.queryByText(say.image.failed)).toBeNull();
    screen.getByTestId("viewer-page");
  });
});

describe("the output of a call", () => {
  const part = (outputRef: string) => ({ kind: "tool", name: "bash", summary: "", input: "", output: "", status: "completed", outputRef }) as unknown as ToolPart;
  const body = (text: string) => ({ status: "loaded", kind: "output", body: text, byteLength: 1, digest: "d" }) as unknown as PayloadResult;

  it("belongs to the call that asked, and a late one to none", async () => {
    const waiting = new Map<unknown, (result: PayloadResult) => void>();
    const loadOutput = (ref: unknown) => new Promise<PayloadResult>((resolve) => void waiting.set(ref, resolve));
    await render(withActions({ loadOutput }, <ToolBody part={part("one")} />));
    await fireEvent(screen.getByTestId("load-output"), "click", {});
    await screen.rerender(withActions({ loadOutput }, <ToolBody part={part("two")} />));
    await fireEvent(screen.getByTestId("load-output"), "click", {});
    await act(async () => waiting.get("two")!(body("second")));
    await act(async () => waiting.get("one")!(body("first")));
    expect(screen.queryByText(/first/)).toBeNull();
    screen.getByText(/second/);
  });

  it("can be asked for again after a failure", async () => {
    const loadOutput = jest.fn<Promise<PayloadResult>, []>().mockRejectedValueOnce(new Error("away")).mockResolvedValue(body("here"));
    await render(withActions({ loadOutput }, <ToolBody part={part("one")} />));
    await fireEvent(screen.getByTestId("load-output"), "click", {});
    screen.getByText(say.tool.failed);
    await fireEvent(screen.getByTestId("load-output"), "click", {});
    screen.getByText(/here/);
  });
});

describe("a diagram", () => {
  const page = (id = "mermaid-block") => webViews.find(({ props }) => props.testID === id)!.props;
  const tell = (data: string, id?: string) => act(async () => page(id).onMessage!({ nativeEvent: { data } } as never));

  it("stays in its own page and ignores what is no message of it", async () => {
    await render(withActions({}, <MermaidBlock source="graph TD; A-->B" />));
    expect(page().onShouldStartLoadWithRequest!({ url: "about:blank" } as never)).toBe(true);
    expect(page().onShouldStartLoadWithRequest!({ url: "data:text/html,<script>1</script>" } as never)).toBe(false);
    for (const data of ["no json", "null", '{"on":"height","height":-4}']) await tell(data);
    expect(page().style).not.toContainEqual({ height: -4 });
  });

  it("becomes its text when its page ends again and again", async () => {
    await render(withActions({}, <MermaidBlock source="graph TD; A-->B" />));
    for (let count = 0; count < 4; count += 1) await act(async () => page().onRenderProcessGone!({} as never));
    screen.getByText(say.diagram.failed);
  });

  it("closes its large view when it fails there", async () => {
    await render(withActions({}, <MermaidBlock source="graph TD; A-->B" />));
    await fireEvent(screen.getByLabelText(say.diagram.large), "click", {});
    await tell('{"on":"failed"}', "mermaid-large");
    expect(screen.queryByTestId("mermaid-large")).toBeNull();
  });
});
