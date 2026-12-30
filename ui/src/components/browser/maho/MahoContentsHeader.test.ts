import { describe, expect, it } from "vitest";

import { MAHO_SEARCH_PLACEHOLDER, mahoHeaderHostText, mahoHeaderTitleText } from "./MahoContentsHeader";

describe("mahoHeaderHostText", () => {
  it("drops a leading www. from the host", () => {
    expect(mahoHeaderHostText("https://www.github.com/ferryx")).toBe("github.com");
    expect(mahoHeaderHostText("https://docs.github.com/a?b=1")).toBe("docs.github.com");
  });

  it("formats file:// and chrome:// URLs cleanly", () => {
    expect(mahoHeaderHostText("file:///tmp/a.html")).toBe("a.html");
    expect(mahoHeaderHostText("file:///tmp/my%20report.html")).toBe("my report.html");
    expect(mahoHeaderHostText("file:///")).toBe("/");
    expect(mahoHeaderHostText("chrome://extensions/")).toBe("chrome://extensions");
  });

  it("falls back to the search placeholder when the URL has no host", () => {
    expect(mahoHeaderHostText(null)).toBe(MAHO_SEARCH_PLACEHOLDER);
    expect(mahoHeaderHostText("about:blank")).toBe(MAHO_SEARCH_PLACEHOLDER);
    expect(mahoHeaderHostText("not a url")).toBe(MAHO_SEARCH_PLACEHOLDER);
  });
});

describe("mahoHeaderTitleText", () => {
  it("returns the trimmed page title when distinct from the host and URL", () => {
    expect(
      mahoHeaderTitleText(
        "  OpenCI — Free CI beta for GitHub repositories  ",
        "https://openci.network/",
        "openci.network",
      ),
    ).toBe("OpenCI — Free CI beta for GitHub repositories");
  });

  it("omits empty or redundant titles matching the host or URL", () => {
    expect(mahoHeaderTitleText("", "https://openci.network/", "openci.network")).toBeNull();
    expect(mahoHeaderTitleText("openci.network", "https://openci.network/", "openci.network")).toBeNull();
    expect(mahoHeaderTitleText("www.openci.network", "https://openci.network/", "openci.network")).toBeNull();
    expect(mahoHeaderTitleText("https://openci.network/", "https://openci.network/", "openci.network")).toBeNull();
  });
});
