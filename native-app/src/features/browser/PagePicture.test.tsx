import { render, screen, waitFor } from "@testing-library/react-native";

import { PagePicture } from "./PagePicture";
import type { Frame } from "./reference";

// Like the picture of a phone: it says that it loaded when it appears and when its source changes, and at no other time.
jest.mock("react-native/Libraries/Image/Image", () => {
  const { createElement, useEffect } = jest.requireActual<typeof import("react")>("react");
  const { View } = jest.requireActual<typeof import("react-native")>("react-native");
  function Picture({ source, onLoad, ...props }: { source: { uri: string }; onLoad: () => void }) {
    useEffect(() => onLoad(), [source.uri]);
    return createElement(View, props);
  }
  return { __esModule: true, default: Picture };
});

const frame = (seq: number, byte: number, streamId = 7) => ({ format: "jpeg", seq, metadata: { streamId }, imageBytes: new Uint8Array([byte]) }) as Frame;

test("every frame is reported as shown, also one that looks like the last ones", async () => {
  const shown: Frame[] = [];
  const caret = [frame(1, 1), frame(2, 2), frame(3, 1), frame(4, 1), frame(5, 1)];
  const view = await render(<PagePicture frame={null} onShown={(now) => shown.push(now)} />);
  for (const [index, now] of caret.entries()) {
    await view.rerender(<PagePicture frame={now} onShown={(drawn) => shown.push(drawn)} />);
    await waitFor(() => expect(shown).toHaveLength(index + 1));
  }
  expect(shown).toEqual(caret);
  expect(screen.getByTestId("page-picture-5")).toHaveStyle({ opacity: 1 });
});

test("a stream that starts again with the same numbers is drawn again", async () => {
  const onShown = jest.fn();
  const view = await render(<PagePicture frame={frame(1, 1)} onShown={onShown} />);
  await waitFor(() => expect(onShown).toHaveBeenCalledTimes(1));
  await view.rerender(<PagePicture frame={null} onShown={onShown} />);
  await view.rerender(<PagePicture frame={frame(1, 1)} onShown={onShown} />);
  await waitFor(() => expect(onShown).toHaveBeenCalledTimes(2));
});
