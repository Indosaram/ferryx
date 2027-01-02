import { alertLinkOf } from "./link";

it.each([
  ["/?panel=decision", { panel: "decision", sessionRef: null }],
  ["/?panel=decision&session=mac%3Asess-abc", { panel: "decision", sessionRef: "mac:sess-abc" }],
  ["/?panel=session&session=mac%3Aa%20b", { panel: "session", sessionRef: "mac:a b" }],
  // Opens the list, and never guesses a session.
  ["/?panel=session&session=nothing", { panel: "session", sessionRef: null }],
  ["/#/supervisor?session=mac%3As", { panel: "decision", sessionRef: "mac:s" }],
  ["/?panel=chat&thread=thr-123", { panel: "chat", threadId: "thr-123" }],
  ["/?panel=chat&session=s1&message=m1", { panel: "chat", sessionId: "s1", messageId: "m1" }],
  ["/?panel=chat&message=m1&session=s1", { panel: "chat", sessionId: "s1", messageId: "m1" }],
  ["/?panel=mail&scheduled=5", { panel: "mail", url: "/?panel=mail&scheduled=5" }],
  ["ferryx-mail-attention", { panel: "mail", url: "ferryx-mail-attention" }],
])("reads %s", (url, link) => expect(alertLinkOf(url)).toEqual(link));

it.each([
  "", "/", "https://evil.test/?panel=decision", "//evil.test/?panel=decision", "javascript:alert(1)", "/?panel=settings", "/?panel=chat",
  "/?panel=decision&session=", "/?panel=decision&session=a%3Ab&session=c%3Ad", "/?panel=decision&session=a:b", "/?panel=decision&session=a%3Ab%0A",
  "/?panel=decision&session=%E2%80%AE", "/?panel=decision&session=a%3Ab&run=rm", "/?panel=decision#x", "/?__proto__=x&panel=decision",
  `/?panel=decision&session=${"a".repeat(3000)}`,
])("refuses %s", (url) => expect(alertLinkOf(url)).toBeNull());
