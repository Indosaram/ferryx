import { linkTarget } from "./links";

test.each([
  ["guide.md", { kind: "file", path: "docs/guide.md" }],
  ["../src/main.rs#L12", { kind: "file", path: "src/main.rs", line: 12 }],
  ["my%20notes.md", { kind: "file", path: "docs/my notes.md" }],
  ["100%.md", { kind: "file", path: "docs/100%.md" }],
  ["/etc/hosts", { kind: "file", path: "/etc/hosts" }],
  ["https://example.com/a", { kind: "web", url: "https://example.com/a" }],
  ["//example.com/a", { kind: "web", url: "https://example.com/a" }],
  ["mailto:a@b.c", { kind: "web", url: "mailto:a@b.c" }],
  // This phone's own loopback carries the proxies, never the computer.
  ["http://localhost:5173/", { kind: "loopback" }],
  ["http://127.0.0.1:80/", { kind: "loopback" }],
  ["http://127.1/", { kind: "loopback" }],
  ["http://[::1]/", { kind: "loopback" }],
  ["javascript:alert(1)", { kind: "refused" }],
  ["intent://scan/#Intent;end", { kind: "refused" }],
  ["data:text/html,x", { kind: "refused" }],
])("%s", (href, target) => {
  expect(linkTarget("docs/index.md", href)).toEqual(target);
});
