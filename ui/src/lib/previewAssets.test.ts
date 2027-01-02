import { describe, expect, it, vi } from "vitest";

import { ASSET_LIMITS, createAssetLoader, type ReadAsset } from "./previewAssets";
import { inlineHtmlAssets } from "./previewHtmlAssets";

const text = (value: string, mediaType: string) => ({ mediaType, bytes: new TextEncoder().encode(value) });

describe("inlineHtmlAssets", () => {
  it("inlines stylesheets, nested url() and srcset, and leaves remote references", async () => {
    const files: Record<string, ReturnType<typeof text>> = {
      '["a.css"]': text("body{background:url(bg.png)}", "text/css"),
      '["a.css","bg.png"]': text("bg", "image/png"),
      '["one.png"]': text("one", "image/png"),
      '["two.png"]': text("two", "image/png"),
    };
    const read = vi.fn<ReadAsset>(async (chain) => files[JSON.stringify(chain)]!);
    const { html, skipped } = await inlineHtmlAssets(
      '<link rel="stylesheet" href="a.css"><img srcset="one.png 1x, two.png 2x" src="https://example.com/x.png">',
      createAssetLoader(read),
    );
    expect(skipped).toEqual([]);
    expect(html).toContain(`data:image/png;base64,${btoa("bg")}`);
    expect(html).toContain(`data:image/png;base64,${btoa("two")} 2x`);
    expect(html).toContain("https://example.com/x.png");
    expect(read).toHaveBeenCalledTimes(4);
  });

  it("reports an import cycle and an oversized asset", async () => {
    const read: ReadAsset = async (chain) =>
      chain[0] === "big.png"
        ? { mediaType: "image/png", bytes: new Uint8Array(ASSET_LIMITS.fileBytes + 1) }
        : text('@import "a.css";', "text/css");
    const { skipped } = await inlineHtmlAssets(
      '<link rel="stylesheet" href="a.css"><img src="big.png">',
      createAssetLoader(read),
    );
    expect(skipped.map((entry) => entry.split(":")[0])).toEqual(["a.css", "big.png"]);
  });

  it("uses plain copy rather than raw host errors when reading an asset fails", async () => {
    const read: ReadAsset = async () => {
      throw Object.assign(new Error("ENOENT: /secret/path/missing.png"), { code: "NOT_FOUND" });
    };
    const { skipped } = await inlineHtmlAssets('<img src="missing.png">', createAssetLoader(read));
    expect(skipped).toEqual(["missing.png: That item no longer exists."]);
  });
});
