import { processLinksForSafety } from "../src/emailHtmlProcessing";
import { detectLanguage } from "../src/languageDetect";
import { blockExternalResources } from "../src/trackerBlocker";

const block = (html: string, blockImages = false) => blockExternalResources(html, { blockImages, blockTrackers: true });

describe("a tracker is found in every spelling of its address", () => {
  const spellings = [
    "https://pixel.mailchimp.com/a.gif",
    "//pixel.mailchimp.com/a.gif",
    "https:\\\\pixel.mailchimp.com\\a.gif",
    "https:/pixel.mailchimp.com/a.gif",
    "https:pixel.mailchimp.com/a.gif",
    "ht&#9;tps://pixel.mail&#10;chimp.com/a.gif",
    "&#1;https://pixel.mailchimp.com/a.gif",
    "https://pixel.mailchimp.com./a.gif",
    "https://pixel.mail%63himp.com/a.gif",
    "https://someone@pixel.mailchimp.com/a.gif",
    "https://pixel.mailchimp.com:443/a.gif",
  ];
  test.each(spellings)("%s", (address) => {
    expect(block(`<img src="${address}">`)).toMatchObject({ trackersBlocked: 1, trackerDomains: ["pixel.mailchimp.com"] });
    expect(block(`<table background="${address}"></table>`)).toMatchObject({ trackersBlocked: 1 });
  });

  test("and a picture that is none stays", () => {
    const html = '<img src="https://example.com/a.png"><p style="background:url(data:image/png;base64,AA)">x</p>';
    expect(block(html)).toMatchObject({ trackersBlocked: 0, imagesBlocked: 0 });
    expect(block(html, true)).toMatchObject({ imagesBlocked: 1 });
  });
});

describe("styles", () => {
  const TRACKER = "https://mailchimp.com/a";
  test.each([
    `p{background:url("${TRACKER})b.png")}`,
    `p{background:\\75 rl(${TRACKER}.png)}`,
    `p{background:u\\72l(${TRACKER}.png)}`,
    `p{background:url(\\68ttps://mailchimp.com/a.png)}`,
    `p{background:url("${TRACKER}.png`,
    `p{background-image:image-set("${TRACKER}.png" 1x)}`,
    `p{background-image:-webkit-image-set("${TRACKER}.png" 1x)}`,
  ])("a tracker is removed: %s", (css) => {
    const found = block(`<p>Hello</p><style>${css}</style>`);
    expect(found).toMatchObject({ trackersBlocked: 1, trackerDomains: ["mailchimp.com"] });
    expect(found.html).not.toContain("mailchimp.com");
  });

  test.each([
    '@import "https://example.com/a.css";',
    "@import url(https://example.com/a.css);",
    "@import url('https://example.com/a.css') screen;",
    '@import/**/"https://example.com/a.css";',
    '@\\69mport "https://example.com/a.css";',
  ])("a style sheet is never a picture: %s", (css) => {
    const { html } = block(`<p>Hello</p><style>${css} p{color:red}</style>`);
    expect(html).not.toContain("example.com");
    expect(html).toContain("p{color:red}");
  });

  test("what only looks like a comment stays", () => {
    const css = 'p{background:url(https://example.com/*a*/b.png)} a::before{content:"/* no */"}';
    expect(block(`<p>Hello</p><style>${css}</style>`).html).toContain(css);
  });

  test("a style made to keep the page busy is done at once", () => {
    for (const piece of ["@import/*", "url(", 'url("', "\\75", "image-set("]) {
      const started = performance.now();
      block(`<p>Hello</p><style>${piece.repeat(40_000)}</style>`);
      expect(performance.now() - started).toBeLessThan(2_000);
    }
  });
});

test.each([
  ["HTTPS://evil.example/login", "https://bank.com", true],
  ["https://evil.example/login", "HTTPS://bank.com", true],
  ["HTTPS://bank.com/a", "https://bank.com", false],
])("a link to %s that says %s", (href, text, suspicious) => {
  expect(processLinksForSafety(`<a href="${href}">${text}</a>`).includes("maho-suspicious-link")).toBe(suspicious);
});

describe("the language of a message", () => {
  const all = ["en", "ko", "ja", "zh"];
  test.each([
    ["Hello, the report is attached. Please read it before the meeting. Best, 김민수", "en"],
    ["We land in Tokyo on Monday and meet the whole team near 渋谷の station at nine in the morning", "en"],
    ["감사합니다!", "ko"],
    ["확인했습니다", "ko"],
    ["Ok", null],
  ])("%s", (text, language) => {
    expect(detectLanguage(text, all)).toBe(language);
  });
});
