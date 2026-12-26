import { expect, test } from "bun:test";
import { resolve } from "node:path";

import { check, documentedScopes, scopesIn } from "./check-mail-disclosures.mjs";

test("scope lists are collected, bare Graph permissions normalised, ordinary strings ignored", () => {
  const source = [
    'scopes: "https://mail.google.com/ openid email",',
    'const MS: &str = "offline_access Calendars.ReadWrite";',
    'field("email"); log("Mail.Send"); open("https://mail.google.com/mail/");',
    '// "https://www.googleapis.com/auth/drive"',
    "#[cfg(test)]",
    "mod tests {",
    '    const T: &str = "https://www.googleapis.com/auth/contacts";',
    "}",
  ].join("\n");
  expect([...scopesIn(source)].sort()).toEqual([
    "email",
    "https://graph.microsoft.com/Calendars.ReadWrite",
    "https://mail.google.com/",
    "offline_access",
    "openid",
  ]);
});

test("only the marked table is the documented list", () => {
  const doc = "| `outside` |\n<!-- scopes:start -->\n| Scope | By |\n| --- | --- |\n| `openid` | x |\n<!-- scopes:end -->\n";
  expect([...documentedScopes(doc)]).toEqual(["openid"]);
});

test("documents match the source and the published page", () => {
  const { scopes, problems } = check(resolve(import.meta.dir, ".."));
  expect(problems).toEqual([]);
  expect(scopes).toContain("https://mail.google.com/");
});
