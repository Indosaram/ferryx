import { invoke } from "@tauri-apps/api/core";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useMemo } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { desktopAssetReader } from "../lib/previewAssetsDesktop";
import { DocumentImage, useAssetLoader } from "./preview/documentAssets";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const asset = { mediaType: "image/png", dataBase64: "AQID" };

function Images({ handle, src }: { handle: string; src: string }) {
  const read = useMemo(() => desktopAssetReader(handle), [handle]);
  return <DocumentImage src={src} alt="pic" loader={useAssetLoader(read)} />;
}

describe("desktop document images", () => {
  let next = 0;
  beforeEach(() => {
    next = 0;
    URL.createObjectURL = vi.fn(() => `blob:${++next}`);
    URL.revokeObjectURL = vi.fn();
    vi.mocked(invoke).mockReset().mockResolvedValue(asset);
  });
  afterEach(cleanup);

  it("asks once for a relative image under StrictMode and paints a Blob URL", async () => {
    render(<StrictMode><Images handle="one" src="a.png" /></StrictMode>);
    await waitFor(() => expect(screen.getByRole("img")).toHaveAttribute("src", "blob:1"));
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("cmd_file_preview_open_asset", { parentHandle: "one", chain: ["a.png"] });
  });

  it("renders an https image directly without a referrer", () => {
    render(<Images handle="one" src="https://example.com/a.png" />);
    expect(screen.getByRole("img")).toHaveAttribute("referrerpolicy", "no-referrer");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("never uses an unsafe scheme as a source", () => {
    render(<Images handle="one" src="javascript:alert(1)" />);
    expect(screen.queryByRole("img")).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });

  it("shows a plain fallback instead of raw request error text", async () => {
    vi.mocked(invoke).mockRejectedValue({ message: "not referenced" });
    render(<Images handle="one" src="a.png" />);
    const errorEl = await screen.findByTestId("document-image-error");
    expect(errorEl).toHaveTextContent(/Image unavailable/);
    expect(errorEl).not.toHaveTextContent("not referenced");
  });

  it("revokes the old URL on a new document and never paints it again", async () => {
    const view = render(<Images handle="one" src="a.png" />);
    await waitFor(() => expect(screen.getByRole("img")).toHaveAttribute("src", "blob:1"));
    let answer: (value: typeof asset) => void = () => {};
    vi.mocked(invoke).mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    view.rerender(<Images handle="two" src="a.png" />);
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:1");
    expect(screen.queryByRole("img")).toBeNull();
    answer(asset);
    await waitFor(() => expect(screen.getByRole("img")).toHaveAttribute("src", "blob:2"));
  });
});
