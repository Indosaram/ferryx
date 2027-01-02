import { run } from "../src/offline";
import type { BodyRequest, OfflineRequest, OfflineWork, PreparedBody } from "../src/request";
import { hostileMail } from "./hostile";

const CANARY = "https://canary.example";
const reading = { blockImages: true, blockTrackers: true, isDark: false, fontFamily: "system-ui", fontSize: 14, background: "#0a0a0a" } as const;

function ask<Kind extends keyof OfflineWork>(request: OfflineWork[Kind]["request"] & { kind: Kind }): OfflineWork[Kind]["answer"] {
  const answer = JSON.parse(run(JSON.stringify({ id: "m1", body: request satisfies OfflineRequest })));
  expect(answer.id).toBe("m1");
  return answer.body;
}
const body = (html: string, more: Partial<BodyRequest> = {}): PreparedBody => ask({ kind: "body", html, ...reading, ...more });
const page = (html: string) => new DOMParser().parseFromString(html, "text/html");

const LOADING_ATTRIBUTES = ["src", "srcset", "poster", "data", "action", "formaction", "ping", "srcdoc"];

describe("a hostile message", () => {
  const cases = hostileMail(CANARY).flatMap(({ name, html }) => [false, true].map((isDark) => [name, isDark ? "dark" : "light", html, isDark] as const));
  test.each(cases)("%s, %s: nothing runs and nothing is asked for", (_name, _theme, html, isDark) => {
    const doc = page(body(html, { isDark }).html);
    expect(doc.documentElement.classList.contains("dark")).toBe(isDark);
    const first = doc.head.firstElementChild;
    expect(first?.getAttribute("http-equiv")).toBe("Content-Security-Policy");
    expect(first?.getAttribute("content")).toBe(
      "default-src 'none'; img-src data: blob: cid:; style-src 'unsafe-inline'; script-src 'none'; form-action 'none'; base-uri 'none'; frame-src 'none';",
    );
    expect(doc.querySelectorAll("script, noscript, iframe, frame, frameset, object, embed, portal, base, link, form, input, button, [http-equiv=refresh i]")).toHaveLength(0);
    for (const element of Array.from(doc.querySelectorAll("*"))) {
      for (const { name, value } of Array.from(element.attributes)) {
        expect(name).not.toMatch(/^on/i);
        if (LOADING_ATTRIBUTES.includes(name)) expect(value).not.toContain(CANARY);
        if (/href$/.test(name)) expect(value.replace(/\s/g, "")).not.toMatch(element.localName === "image" ? /^(javascript|vbscript):/i : /^(javascript|vbscript|data):/i);
      }
    }
  });

  test("an answer carries the id of its question, and a question it does not understand fails", () => {
    expect(() => run("{")).toThrow();
    expect(JSON.parse(run(JSON.stringify({ id: "other", body: { kind: "segments", html: "<p>Hi</p>" } })))).toEqual({ id: "other", body: { segments: ["Hi"] } });
  });
});

describe("the page of a message", () => {
  test("counts what it blocked, and shows secure pictures once they are allowed", () => {
    const html = `<img src="${CANARY}/a.png"><img src="https://mailchimp.com/b.png">`;
    expect(body(html)).toMatchObject({ blockedCount: 1, trackersBlocked: 1, trackerDomains: ["mailchimp.com"] });
    const allowed = body(html, { blockImages: false });
    expect(allowed.blockedCount).toBe(0);
    expect(allowed.html).toContain(`src="${CANARY}/a.png"`);
    expect(allowed.html).not.toContain("mailchimp.com/b.png");
    expect(allowed.html).toContain("img-src https: data: blob: cid:;");
  });

  test("is as tall as its content, at the width of the screen", () => {
    const tall = body('<style>p{min-height:50vh}</style><div style="min-height:100vh;width:50vw">x</div>').html;
    expect(tall).toContain("min-height:375px");
    expect(tall).toContain("min-height:750px;width:50vw");
    expect(page(tall).querySelector("meta[name=viewport]")?.getAttribute("content")).toBe("width=device-width, initial-scale=1, maximum-scale=1");
  });

  test("names an address in the text so that the app can write to it without a script", () => {
    expect(page(body("<p>Ask ada@example.com.</p>").html).querySelector("a.maho-email-link")?.getAttribute("href")).toBe("mailto:ada@example.com");
  });

  test("takes its colors and type from the app", () => {
    const dark = body("<p>Hi</p>", { isDark: true, fontFamily: "Georgia", fontSize: 90, background: "#101010" }).html;
    expect(page(dark).documentElement.classList.contains("dark")).toBe(true);
    expect(dark).toContain("#efefef");
    expect(dark).toContain("Georgia, 'Times New Roman', serif");
    expect(dark).toContain("font-size: 24px");
  });
});

describe("a translation", () => {
  const html = '<style>p{color:red}</style><p>Good <b>morning</b>, Ada</p><script>no()</script>';
  test("replaces the text and keeps the layout", () => {
    expect(ask({ kind: "segments", html }).segments).toEqual(["Good", "morning", ", Ada"]);
    const doc = page(body(html, { translation: ["Guten", "Morgen", ", Ada <3"] }).html);
    expect(doc.querySelector("p")?.innerHTML).toBe("Guten <b>Morgen</b>, Ada &lt;3");
  });
  test("that does not fit the message fails instead of mixing it up", () => {
    expect(() => body(html, { translation: ["Guten"] })).toThrow();
  });
});

test("a printed message shows markup in its header as text and loads nothing", () => {
  const { html } = ask({ kind: "print", subject: "<b>Hi</b>", fields: [["From", "<ada@example.com>"]], html: `<img src="${CANARY}/x"><p style="color:red">Body</p><script>1</script>`, text: "" });
  expect(html).toContain("&lt;b&gt;Hi&lt;/b&gt;");
  expect(html).toContain("&lt;ada@example.com&gt;");
  expect(html).toContain('<p style="color:red">Body</p>');
  expect(html).not.toContain(CANARY);
  expect(html).not.toContain("<script");
  expect(ask({ kind: "print", subject: "", fields: [], html: null, text: "a < b" }).html).toContain("a &lt; b</pre>");
});
