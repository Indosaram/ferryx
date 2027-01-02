import { describe, expect, it } from "vitest";

import {
  detectIssueReference,
  detectIssueUrl,
  ISSUE_TRACKER_PROVIDER_META,
  ISSUE_TRACKER_PROVIDERS,
} from "./issueTracker";

describe("issueTracker URL and key auto-detection", () => {
  it("lists all four supported providers in selector order", () => {
    expect(ISSUE_TRACKER_PROVIDERS).toEqual(["github", "linear", "gitlab", "jira"]);
    expect(ISSUE_TRACKER_PROVIDER_META.github.inputLabel).toBe("GitHub issue");
    expect(ISSUE_TRACKER_PROVIDER_META.linear.inputLabel).toBe("Linear issue");
    expect(ISSUE_TRACKER_PROVIDER_META.gitlab.inputLabel).toBe("GitLab issue");
    expect(ISSUE_TRACKER_PROVIDER_META.jira.inputLabel).toBe("Jira issue");
  });

  it("auto-detects Linear URLs with or without slug suffix", () => {
    expect(detectIssueUrl("https://linear.app/acme/issue/ENG-123/fix-auth-race")).toEqual({
      provider: "linear",
      key: "ENG-123",
      project: "ENG",
      baseUrl: "https://api.linear.app/graphql",
      source: "url",
    });
    expect(detectIssueUrl("linear.app/acme/issue/eng-7")).toEqual({
      provider: "linear",
      key: "ENG-7",
      project: "ENG",
      baseUrl: "https://api.linear.app/graphql",
      source: "url",
    });
  });

  it("auto-detects GitLab cloud, nested subgroup, and self-hosted URLs", () => {
    expect(detectIssueUrl("https://gitlab.com/acme/widgets/-/issues/42")).toEqual({
      provider: "gitlab",
      key: "#42",
      project: "acme/widgets",
      baseUrl: "https://gitlab.com",
      source: "url",
    });
    expect(
      detectIssueUrl("https://git.corp.internal:8443/platform/core/api/-/issues/99"),
    ).toEqual({
      provider: "gitlab",
      key: "#99",
      project: "platform/core/api",
      baseUrl: "https://git.corp.internal:8443",
      source: "url",
    });
    expect(detectIssueUrl("https://gitlab.com/acme/widgets/issues/7")).toEqual({
      provider: "gitlab",
      key: "#7",
      project: "acme/widgets",
      baseUrl: "https://gitlab.com",
      source: "url",
    });
  });

  it("auto-detects Jira Cloud browse, project issue, board selectedIssue, and self-hosted URLs", () => {
    expect(detectIssueUrl("https://acme.atlassian.net/browse/PROJ-99")).toEqual({
      provider: "jira",
      key: "PROJ-99",
      project: "PROJ",
      baseUrl: "https://acme.atlassian.net",
      source: "url",
    });
    expect(
      detectIssueUrl(
        "https://acme.atlassian.net/jira/software/projects/PROJ/boards/2?selectedIssue=PROJ-108",
      ),
    ).toEqual({
      provider: "jira",
      key: "PROJ-108",
      project: "PROJ",
      baseUrl: "https://acme.atlassian.net",
      source: "url",
    });
    expect(
      detectIssueUrl("https://acme.atlassian.net/jira/software/projects/PROJ/issues/PROJ-55"),
    ).toEqual({
      provider: "jira",
      key: "PROJ-55",
      project: "PROJ",
      baseUrl: "https://acme.atlassian.net",
      source: "url",
    });
    expect(detectIssueUrl("https://jira.corp.internal/browse/CORE-7")).toEqual({
      provider: "jira",
      key: "CORE-7",
      project: "CORE",
      baseUrl: "https://jira.corp.internal",
      source: "url",
    });
  });

  it("auto-detects GitHub URLs and respects bare keys under selected provider", () => {
    expect(detectIssueUrl("https://github.com/acme/widgets/issues/12#issuecomment-1")).toEqual({
      provider: "github",
      key: "#12",
      project: "acme/widgets",
      baseUrl: "https://api.github.com",
      source: "url",
    });

    expect(detectIssueReference("ENG-123", "linear")).toEqual({
      provider: "linear",
      key: "ENG-123",
      project: "ENG",
      source: "key",
    });
    expect(detectIssueReference("PROJ-99", "jira")).toEqual({
      provider: "jira",
      key: "PROJ-99",
      project: "PROJ",
      source: "key",
    });
    expect(detectIssueReference("acme/widgets#42", "gitlab")).toEqual({
      provider: "gitlab",
      key: "#42",
      project: "acme/widgets",
      source: "key",
    });
    expect(detectIssueReference("12", "github")).toEqual({
      provider: "github",
      key: "#12",
      source: "key",
    });
  });

  it("rejects URLs with embedded credentials, invalid schemes, control chars, or non-issues", () => {
    for (const bad of [
      "",
      "   ",
      "https://user:secret@gitlab.com/acme/widgets/-/issues/42",
      "javascript:alert(1)",
      "file:///etc/passwd",
      "https://github.com/acme/widgets/pull/12",
      "https://linear.app/acme/team/ENG",
      "https://acme.atlassian.net/browse/not-valid-key",
      "https://linear.app/acme/issue/ENG-1\u0007",
      "https://linear.app/acme/issue/ENG-1\n--repo=evil",
    ]) {
      expect(detectIssueUrl(bad), bad).toBeNull();
    }
  });
});
