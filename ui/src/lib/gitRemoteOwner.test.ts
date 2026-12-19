import { describe, expect, it } from "vitest";

import { gitRemoteOwner, monogramLetters, monogramToneFor, MONOGRAM_TONES } from "./gitRemoteOwner";

describe("gitRemoteOwner", () => {
  it("parses the owner from an SSH remote", () => {
    expect(gitRemoteOwner("git@github.com:Indosaram/ferryx.git")).toBe("indosaram");
  });

  it("parses the owner from an HTTPS remote", () => {
    expect(gitRemoteOwner("https://github.com/Daangn/webchat.git")).toBe("daangn");
  });

  it("lowercases github.com owners", () => {
    expect(gitRemoteOwner("git@github.com:SomeOrg/Repo")).toBe("someorg");
  });

  it("keeps host casing for non-github hosts", () => {
    expect(gitRemoteOwner("git@gitlab.com:MyOrg/repo.git")).toBe("MyOrg");
  });

  it("returns null for local-only projects", () => {
    expect(gitRemoteOwner(null)).toBeNull();
    expect(gitRemoteOwner(undefined)).toBeNull();
    expect(gitRemoteOwner("")).toBeNull();
  });

  it("returns null when there is no owner segment", () => {
    expect(gitRemoteOwner("git@github.com:repo.git")).toBeNull();
  });
});

describe("monogramLetters", () => {
  it("uses up to two letters of a single word", () => {
    expect(monogramLetters("ferryx")).toBe("FE");
    expect(monogramLetters("site")).toBe("SI");
  });

  it("uses the first letter of each of two words", () => {
    expect(monogramLetters("pirate talk")).toBe("PT");
    expect(monogramLetters("my-cool-app")).toBe("MC");
  });

  it("falls back for empty labels", () => {
    expect(monogramLetters("   ")).toBe("?");
  });
});

describe("monogramToneFor", () => {
  it("is stable for the same seed", () => {
    expect(monogramToneFor("ferryx")).toBe(monogramToneFor("ferryx"));
  });

  it("returns a known tone", () => {
    expect(MONOGRAM_TONES).toContain(monogramToneFor("ferryx"));
  });
});
