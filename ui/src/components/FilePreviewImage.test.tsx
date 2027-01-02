import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { FilePreviewImage } from "./FilePreviewImage";
import type { FilePreviewImageProps, FilePreviewPayload } from "../lib/filePreviewTypes";

/**
 * Task 4 renderer tests.
 *
 * Every assertion is driven by real DOM events (`load` / `error` on the actual
 * `img`, pointer events on the viewport). No timers, no sleeps: the browser
 * signals the renderer consumes are exactly the signals these tests dispatch.
 */

afterEach(() => {
  cleanup();
});

function imagePayload(overrides: Partial<FilePreviewPayload> = {}): FilePreviewPayload {
  return {
    handle: "handle-a",
    displayName: "screenshot.png",
    kind: "image",
    byteLength: 24_576,
    encoding: null,
    mediaType: "image/png",
    mediaUrl: "http://127.0.0.1:52341/preview/handle-a",
    text: null,
    lineCount: null,
    target: null,
    resolvedPath: null,
    ...overrides,
  };
}

function handlers() {
  return {
    onReload: vi.fn<FilePreviewImageProps["onReload"]>(),
    onExternalOpen: vi.fn<FilePreviewImageProps["onExternalOpen"]>(),
    onFailure: vi.fn<FilePreviewImageProps["onFailure"]>(),
  };
}

type Handlers = ReturnType<typeof handlers>;

function renderImage(payload: FilePreviewPayload, generation = 1, spies: Handlers = handlers()) {
  const view = render(
    <FilePreviewImage
      payload={payload}
      generation={generation}
      onReload={spies.onReload}
      onExternalOpen={spies.onExternalOpen}
      onFailure={spies.onFailure}
    />,
  );
  return { ...view, spies };
}

/** jsdom never decodes; publish the intrinsic size the browser would report. */
function loadImage(img: HTMLImageElement, width: number, height: number) {
  Object.defineProperty(img, "naturalWidth", { configurable: true, value: width });
  Object.defineProperty(img, "naturalHeight", { configurable: true, value: height });
  fireEvent.load(img);
}

function viewport(): HTMLElement {
  return screen.getByTestId("file-preview-image-viewport");
}

function drag(target: HTMLElement, from: { x: number; y: number }, to: { x: number; y: number }) {
  fireEvent.pointerDown(target, { pointerId: 7, clientX: from.x, clientY: from.y, button: 0 });
  fireEvent.pointerMove(target, { pointerId: 7, clientX: to.x, clientY: to.y });
  fireEvent.pointerUp(target, { pointerId: 7, clientX: to.x, clientY: to.y });
}

describe("FilePreviewImage source admission", () => {
  it("renders the capability URL for every allowlisted raster type", () => {
    for (const mediaType of ["image/png", "image/jpeg", "image/gif", "image/webp", "image/bmp", "image/x-icon", "image/svg+xml"]) {
      const payload = imagePayload({ mediaType, mediaUrl: `http://127.0.0.1:52341/preview/${mediaType}` });
      const { unmount } = renderImage(payload);
      const img = screen.getByRole("img") as HTMLImageElement;
      expect(img.getAttribute("src")).toBe(payload.mediaUrl);
      expect(img).toHaveAttribute("alt", "screenshot.png");
      unmount();
    }
  });

  it("renders an SVG payload as an img and not a document", () => {
    const spies = handlers();
    renderImage(
      imagePayload({ displayName: "diagram.svg", mediaType: "image/svg+xml", mediaUrl: "http://127.0.0.1:52341/preview/svg" }),
      1,
      spies,
    );

    const img = screen.getByRole("img") as HTMLImageElement;
    expect(img.getAttribute("src")).toBe("http://127.0.0.1:52341/preview/svg");
    expect(document.querySelector("iframe, object, embed")).toBeNull();
    expect(spies.onFailure).not.toHaveBeenCalled();
  });

  it("never creates an img source when metadata is missing", () => {
    const spies = handlers();
    renderImage(imagePayload({ mediaUrl: null }), 1, spies);

    expect(document.querySelector("img")).toBeNull();
    expect(spies.onFailure).toHaveBeenCalledTimes(1);
    expect(spies.onFailure.mock.calls[0][0].reason).toBe("UnsupportedFormat");
  });

  it("reports unsupported metadata exactly once per generation", () => {
    const spies = handlers();
    const { rerender } = renderImage(imagePayload({ mediaType: "image/heic" }), 1, spies);
    rerender(
      <FilePreviewImage
        payload={imagePayload({ mediaType: "image/heic" })}
        generation={1}
        onReload={spies.onReload}
        onExternalOpen={spies.onExternalOpen}
        onFailure={spies.onFailure}
      />,
    );

    expect(spies.onFailure).toHaveBeenCalledTimes(1);
  });
});

describe("FilePreviewImage zoom and pan", () => {
  it("starts fitted and reports intrinsic dimensions after load", () => {
    renderImage(imagePayload());
    const img = screen.getByRole("img") as HTMLImageElement;
    loadImage(img, 1600, 900);

    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("Fit");
    expect(screen.getByTestId("file-preview-image-dimensions")).toHaveTextContent("1600 × 900");
    expect(img.style.width).toBe("");
  });

  it("switches to 100% at the intrinsic pixel size", () => {
    renderImage(imagePayload());
    const img = screen.getByRole("img") as HTMLImageElement;
    loadImage(img, 800, 600);

    fireEvent.click(screen.getByRole("button", { name: "Actual size" }));

    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("100%");
    expect(img.style.width).toBe("800px");
  });

  it("steps zoom by 10 percentage points and clamps at 10% and 800%", () => {
    renderImage(imagePayload());
    loadImage(screen.getByRole("img") as HTMLImageElement, 400, 400);

    fireEvent.click(screen.getByRole("button", { name: "Actual size" }));
    const zoomIn = screen.getByRole("button", { name: "Zoom in" });
    const zoomOut = screen.getByRole("button", { name: "Zoom out" });
    const readout = screen.getByTestId("file-preview-image-zoom");

    fireEvent.click(zoomIn);
    expect(readout).toHaveTextContent("110%");

    for (let i = 0; i < 100; i += 1) fireEvent.click(zoomIn);
    expect(readout).toHaveTextContent("800%");
    expect(zoomIn).toBeDisabled();

    for (let i = 0; i < 100; i += 1) fireEvent.click(zoomOut);
    expect(readout).toHaveTextContent("10%");
    expect(zoomOut).toBeDisabled();
  });

  it("steps zoom from the actual fit percentage, not from 100%", () => {
    renderImage(imagePayload());
    const host = viewport();
    Object.defineProperty(host, "clientWidth", { configurable: true, value: 500 });
    Object.defineProperty(host, "clientHeight", { configurable: true, value: 400 });
    loadImage(screen.getByRole("img") as HTMLImageElement, 2000, 1000);

    // Fit draws at min(500/2000, 400/1000) = 25%.
    fireEvent.click(screen.getByRole("button", { name: "Zoom in" }));
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("35%");

    fireEvent.click(screen.getByRole("button", { name: "Fit" }));
    fireEvent.click(screen.getByRole("button", { name: "Zoom out" }));
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("15%");
  });

  it("pans immediately via drag in fit and zoomed modes, and resets pan, zoom, and rotation together", () => {
    renderImage(imagePayload());
    loadImage(screen.getByRole("img") as HTMLImageElement, 2000, 1500);

    // Dragging works right away in Fit mode as well as zoomed mode.
    drag(viewport(), { x: 100, y: 100 }, { x: 160, y: 130 });
    expect(screen.getByTestId("file-preview-image-canvas").style.transform).toBe("translate(60px, 30px)");

    fireEvent.click(screen.getByRole("button", { name: "Actual size" }));
    expect(screen.getByRole("img")).toHaveClass("shrink-0", "max-w-none", "max-h-none");
    drag(viewport(), { x: 100, y: 100 }, { x: 160, y: 130 });
    expect(screen.getByTestId("file-preview-image-canvas").style.transform).toBe("translate(60px, 30px)");

    fireEvent.click(screen.getByTestId("file-preview-image-rotate"));
    expect(screen.getByTestId("file-preview-image-rotation")).toHaveTextContent("90°");

    fireEvent.click(screen.getByRole("button", { name: "Reset view" }));
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("Fit");
    expect(screen.getByTestId("file-preview-image-canvas").style.transform).toBe("");
    expect(screen.queryByTestId("file-preview-image-rotation")).toBeNull();
  });

  it("zooms via mouse wheel, trackpad ctrl+wheel pinch, double-click, and keyboard shortcuts", () => {
    renderImage(imagePayload());
    const host = viewport();
    Object.defineProperty(host, "clientWidth", { configurable: true, value: 800 });
    Object.defineProperty(host, "clientHeight", { configurable: true, value: 600 });
    loadImage(screen.getByRole("img") as HTMLImageElement, 1600, 1200);

    // Plain wheel up zooms in from 50% fit.
    fireEvent.wheel(host, { deltaY: -120, clientX: 400, clientY: 300 });
    const afterWheel = Number(screen.getByTestId("file-preview-image-zoom").textContent?.replace("%", ""));
    expect(afterWheel).toBeGreaterThan(50);

    // Pinch ctrl+wheel down zooms out.
    fireEvent.wheel(host, { deltaY: 60, ctrlKey: true, clientX: 400, clientY: 300 });
    const afterPinchOut = Number(screen.getByTestId("file-preview-image-zoom").textContent?.replace("%", ""));
    expect(afterPinchOut).toBeLessThan(afterWheel);

    // Keyboard shortcuts: 0 resets to Fit, 1 jumps to 100%, + steps up, - steps down, r rotates.
    fireEvent.keyDown(host, { key: "0" });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("Fit");
    fireEvent.keyDown(host, { key: "1" });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("100%");
    fireEvent.keyDown(host, { key: "+" });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("110%");
    fireEvent.keyDown(host, { key: "-" });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("100%");
    fireEvent.keyDown(host, { key: "r" });
    expect(screen.getByTestId("file-preview-image-rotation")).toHaveTextContent("90%".replace("%", "°"));

    // Double-click toggles between zoomed and Fit.
    fireEvent.doubleClick(host, { clientX: 400, clientY: 300 });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("Fit");
    fireEvent.doubleClick(host, { clientX: 400, clientY: 300 });
    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("100%");
  });

  it("toggles checkerboard background for transparent images", () => {
    renderImage(imagePayload({ mediaType: "image/png" }));
    expect(viewport()).toHaveAttribute("data-checkerboard", "true");
    fireEvent.click(screen.getByTestId("file-preview-image-checkerboard"));
    expect(viewport()).toHaveAttribute("data-checkerboard", "false");
  });

  it("returns to fit and clears pan when a new generation replaces the image", () => {
    const spies = handlers();
    const { rerender } = renderImage(imagePayload(), 1, spies);
    loadImage(screen.getByRole("img") as HTMLImageElement, 2000, 1500);
    fireEvent.click(screen.getByRole("button", { name: "Actual size" }));
    drag(viewport(), { x: 0, y: 0 }, { x: 40, y: 40 });

    rerender(
      <FilePreviewImage
        payload={imagePayload({ handle: "handle-b", displayName: "b.png", mediaUrl: "http://127.0.0.1:52341/preview/handle-b" })}
        generation={2}
        onReload={spies.onReload}
        onExternalOpen={spies.onExternalOpen}
        onFailure={spies.onFailure}
      />,
    );

    expect(screen.getByTestId("file-preview-image-zoom")).toHaveTextContent("Fit");
    expect(screen.getByTestId("file-preview-image-canvas").style.transform).toBe("");
    expect((screen.getByRole("img") as HTMLImageElement).getAttribute("src")).toBe(
      "http://127.0.0.1:52341/preview/handle-b",
    );
  });
});

describe("FilePreviewImage failure handling", () => {
  it("hands a decode failure to the controller instead of a local error view", () => {
    const spies = handlers();
    renderImage(imagePayload({ displayName: "corrupt.png" }), 1, spies);
    const img = screen.getByRole("img") as HTMLImageElement;

    fireEvent.error(img);

    expect(spies.onFailure).toHaveBeenCalledTimes(1);
    expect(spies.onFailure.mock.calls[0][0]).toMatchObject({ reason: null, details: null });
    expect(screen.queryByTestId("file-preview-image-error")).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("reports one failure per failed load, not one per render", () => {
    const spies = handlers();
    const payload = imagePayload();
    const { rerender } = renderImage(payload, 1, spies);
    fireEvent.error(screen.getByRole("img") as HTMLImageElement);

    rerender(
      <FilePreviewImage
        payload={payload}
        generation={1}
        onReload={spies.onReload}
        onExternalOpen={spies.onExternalOpen}
        onFailure={spies.onFailure}
      />,
    );

    expect(spies.onFailure).toHaveBeenCalledTimes(1);
  });

  it("ignores a late error from an image the modal already replaced", () => {
    const spies = handlers();
    const { rerender } = renderImage(imagePayload(), 1, spies);
    const stale = screen.getByRole("img") as HTMLImageElement;

    rerender(
      <FilePreviewImage
        payload={imagePayload({ handle: "handle-b", displayName: "b.png", mediaUrl: "http://127.0.0.1:52341/preview/handle-b" })}
        generation={2}
        onReload={spies.onReload}
        onExternalOpen={spies.onExternalOpen}
        onFailure={spies.onFailure}
      />,
    );

    fireEvent.error(stale);

    expect(spies.onFailure).not.toHaveBeenCalled();
    expect(screen.getByRole("img")).toBeInTheDocument();
  });

  it("ignores a late load from an image the modal already replaced", () => {
    const spies = handlers();
    const { rerender } = renderImage(imagePayload(), 1, spies);
    const stale = screen.getByRole("img") as HTMLImageElement;

    rerender(
      <FilePreviewImage
        payload={imagePayload({ handle: "handle-b", displayName: "b.png", mediaUrl: "http://127.0.0.1:52341/preview/handle-b" })}
        generation={2}
        onReload={spies.onReload}
        onExternalOpen={spies.onExternalOpen}
        onFailure={spies.onFailure}
      />,
    );

    loadImage(stale, 4000, 3000);

    expect(screen.queryByTestId("file-preview-image-dimensions")).toBeNull();
  });
});

describe("FilePreviewImage expanded lightbox view", () => {
  it("expand opens dialog showing an img with the same src", () => {
    const payload = imagePayload({ mediaUrl: "http://127.0.0.1:52341/preview/screenshot.png" });
    renderImage(payload);

    const expandButton = screen.getByTestId("file-preview-image-expand");
    expect(expandButton).toBeDisabled();

    const img = screen.getByRole("img") as HTMLImageElement;
    loadImage(img, 1920, 1080);

    expect(expandButton).toBeEnabled();
    fireEvent.click(expandButton);

    const dialog = screen.getByRole("dialog", { name: "Expanded image" });
    expect(dialog).toBeInTheDocument();
    expect(dialog).toHaveAttribute("data-testid", "file-preview-image-lightbox");
    expect(dialog).toHaveAttribute("aria-modal", "true");

    const lightboxClose = screen.getByTestId("file-preview-image-lightbox-close");
    expect(lightboxClose).toBeInTheDocument();
    expect(lightboxClose).toHaveFocus();

    const dialogImg = dialog.querySelector("img") as HTMLImageElement;
    expect(dialogImg).not.toBeNull();
    expect(dialogImg.getAttribute("src")).toBe(payload.mediaUrl);
    expect(dialogImg.getAttribute("alt")).toBe(payload.displayName);
  });

  it("Escape closes the expanded dialog, stops propagation and restores focus to expand button", () => {
    const outerKeyDown = vi.fn();
    renderImage(imagePayload());
    document.addEventListener("keydown", outerKeyDown);
    loadImage(screen.getByRole("img") as HTMLImageElement, 1200, 800);

    const expandButton = screen.getByTestId("file-preview-image-expand");
    fireEvent.click(expandButton);
    expect(screen.getByTestId("file-preview-image-lightbox")).toBeInTheDocument();

    fireEvent.keyDown(screen.getByTestId("file-preview-image-lightbox-close"), { key: "Escape" });
    document.removeEventListener("keydown", outerKeyDown);

    expect(screen.queryByTestId("file-preview-image-lightbox")).toBeNull();
    expect(expandButton).toHaveFocus();
    expect(outerKeyDown).not.toHaveBeenCalled();
  });

  it("backdrop click closes the expanded dialog and restores focus", () => {
    renderImage(imagePayload());
    loadImage(screen.getByRole("img") as HTMLImageElement, 1200, 800);

    const expandButton = screen.getByTestId("file-preview-image-expand");
    fireEvent.click(expandButton);
    const dialog = screen.getByTestId("file-preview-image-lightbox");

    fireEvent.click(dialog);

    expect(screen.queryByTestId("file-preview-image-lightbox")).toBeNull();
    expect(expandButton).toHaveFocus();
  });

  it("close button closes the expanded dialog and restores focus", () => {
    renderImage(imagePayload());
    loadImage(screen.getByRole("img") as HTMLImageElement, 1200, 800);

    const expandButton = screen.getByTestId("file-preview-image-expand");
    fireEvent.click(expandButton);

    const closeButton = screen.getByTestId("file-preview-image-lightbox-close");
    fireEvent.click(closeButton);

    expect(screen.queryByTestId("file-preview-image-lightbox")).toBeNull();
    expect(expandButton).toHaveFocus();
  });
});
