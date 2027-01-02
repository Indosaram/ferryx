export const ISSUE_TRACKER_PROVIDERS = ["github", "linear", "gitlab", "jira"] as const;

export type IssueTrackerProviderKind = (typeof ISSUE_TRACKER_PROVIDERS)[number];

export type IssueTrackerProviderMeta = {
  id: IssueTrackerProviderKind;
  label: string;
  inputLabel: string;
  placeholder: string;
};

export const ISSUE_TRACKER_PROVIDER_META: Record<IssueTrackerProviderKind, IssueTrackerProviderMeta> = {
  github: {
    id: "github",
    label: "GitHub",
    inputLabel: "GitHub issue",
    placeholder: "12 or https://github.com/owner/repo/issues/12",
  },
  linear: {
    id: "linear",
    label: "Linear",
    inputLabel: "Linear issue",
    placeholder: "ENG-123 or https://linear.app/team/issue/ENG-123",
  },
  gitlab: {
    id: "gitlab",
    label: "GitLab",
    inputLabel: "GitLab issue",
    placeholder: "#42 or https://gitlab.com/group/repo/-/issues/42",
  },
  jira: {
    id: "jira",
    label: "Jira",
    inputLabel: "Jira issue",
    placeholder: "PROJ-99 or https://company.atlassian.net/browse/PROJ-99",
  },
};

export type DetectedIssueReference = {
  provider: IssueTrackerProviderKind;
  key: string;
  project?: string;
  baseUrl?: string;
  source: "url" | "key";
};

const MAX_ISSUE_REF_CHARS = 512;
const ALPHA_ISSUE_KEY_RE = /^[A-Za-z][A-Za-z0-9_]{0,19}-[1-9][0-9]{0,9}$/;
const POSITIVE_INT_RE = /^[1-9][0-9]{0,9}$/;
const REPO_SEGMENT_RE = /^[A-Za-z0-9_][A-Za-z0-9._-]{0,99}$/;

function hasControlChars(value: string): boolean {
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

function isRepoSegment(segment: string): boolean {
  return (
    REPO_SEGMENT_RE.test(segment) &&
    !segment.startsWith(".") &&
    !segment.startsWith("-") &&
    !segment.endsWith(".")
  );
}

/**
 * Auto-detects the issue tracker provider and normalized key from a pasted URL.
 * Supports GitHub, Linear, GitLab (cloud and self-hosted `/-/issues/<n>`), and
 * Jira (Atlassian Cloud and self-hosted `/browse/<KEY>` or `?selectedIssue=<KEY>`).
 */
export function detectIssueUrl(raw: string): DetectedIssueReference | null {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_ISSUE_REF_CHARS || hasControlChars(trimmed)) {
    return null;
  }
  const lowered = trimmed.toLowerCase();
  let candidate: string;
  if (trimmed.includes("://")) {
    candidate = trimmed;
  } else if (
    lowered.startsWith("github.com/") ||
    lowered.startsWith("linear.app/") ||
    lowered.startsWith("gitlab.com/")
  ) {
    candidate = `https://${trimmed}`;
  } else {
    return null;
  }

  let parsed: URL;
  try {
    parsed = new URL(candidate);
  } catch {
    return null;
  }

  if (
    (parsed.protocol !== "http:" && parsed.protocol !== "https:") ||
    parsed.username !== "" ||
    parsed.password !== ""
  ) {
    return null;
  }

  const host = parsed.hostname.toLowerCase();
  const origin = parsed.origin;
  const segments = parsed.pathname.split("/").filter(Boolean);

  // 1. Linear: https://linear.app/<workspace>/issue/<KEY>[/<slug>]
  if (host === "linear.app") {
    if (
      segments.length >= 3 &&
      segments[1].toLowerCase() === "issue" &&
      ALPHA_ISSUE_KEY_RE.test(segments[2])
    ) {
      const key = segments[2].toUpperCase();
      return {
        provider: "linear",
        key,
        project: key.split("-")[0],
        baseUrl: "https://api.linear.app/graphql",
        source: "url",
      };
    }
    return null;
  }

  // 2. GitHub: https://github.com/<owner>/<repo>/issues/<number>
  if (host === "github.com") {
    if (
      segments.length === 4 &&
      segments[2] === "issues" &&
      isRepoSegment(segments[0]) &&
      isRepoSegment(segments[1]) &&
      POSITIVE_INT_RE.test(segments[3])
    ) {
      return {
        provider: "github",
        key: `#${segments[3]}`,
        project: `${segments[0]}/${segments[1]}`,
        baseUrl: "https://api.github.com",
        source: "url",
      };
    }
    return null;
  }

  // 3. GitLab (gitlab.com OR self-hosted): https://<host>/<group...>/<repo>/-/issues/<number>
  const dashIdx = segments.indexOf("-");
  if (
    dashIdx >= 2 &&
    segments[dashIdx + 1] === "issues" &&
    segments.length === dashIdx + 3 &&
    POSITIVE_INT_RE.test(segments[dashIdx + 2])
  ) {
    const projectSegments = segments.slice(0, dashIdx);
    if (projectSegments.every(isRepoSegment)) {
      return {
        provider: "gitlab",
        key: `#${segments[dashIdx + 2]}`,
        project: projectSegments.join("/"),
        baseUrl: origin,
        source: "url",
      };
    }
  }

  // Legacy GitLab URL without `/-/` on gitlab.com or gitlab.* hosts
  if ((host === "gitlab.com" || host.startsWith("gitlab.")) && segments.length >= 4) {
    const len = segments.length;
    if (segments[len - 2] === "issues" && POSITIVE_INT_RE.test(segments[len - 1])) {
      const projectSegments = segments.slice(0, len - 2);
      if (projectSegments.every(isRepoSegment)) {
        return {
          provider: "gitlab",
          key: `#${segments[len - 1]}`,
          project: projectSegments.join("/"),
          baseUrl: origin,
          source: "url",
        };
      }
    }
  }

  // 4. Jira (Atlassian Cloud OR self-hosted):
  //    - ?selectedIssue=PROJ-99
  //    - /browse/PROJ-99
  //    - /jira/software/projects/PROJ/issues/PROJ-99 or /projects/PROJ/issues/PROJ-99
  const selectedIssue = parsed.searchParams.get("selectedIssue");
  if (selectedIssue && ALPHA_ISSUE_KEY_RE.test(selectedIssue)) {
    const key = selectedIssue.toUpperCase();
    return {
      provider: "jira",
      key,
      project: key.split("-")[0],
      baseUrl: origin,
      source: "url",
    };
  }

  if (
    segments.length === 2 &&
    segments[0].toLowerCase() === "browse" &&
    ALPHA_ISSUE_KEY_RE.test(segments[1])
  ) {
    const key = segments[1].toUpperCase();
    return {
      provider: "jira",
      key,
      project: key.split("-")[0],
      baseUrl: origin,
      source: "url",
    };
  }

  const issuesIdx = segments.indexOf("issues");
  if (issuesIdx >= 0 && issuesIdx + 1 < segments.length && ALPHA_ISSUE_KEY_RE.test(segments[issuesIdx + 1])) {
    const isJiraHost =
      host.endsWith(".atlassian.net") ||
      host.startsWith("jira.") ||
      segments[0]?.toLowerCase() === "jira" ||
      (issuesIdx >= 2 && segments[issuesIdx - 2]?.toLowerCase() === "projects");
    if (isJiraHost) {
      const key = segments[issuesIdx + 1].toUpperCase();
      return {
        provider: "jira",
        key,
        project: key.split("-")[0],
        baseUrl: origin,
        source: "url",
      };
    }
  }

  return null;
}

/**
 * Resolves a pasted URL (auto-detecting provider) or a bare issue reference interpreted under
 * `selectedProvider`.
 */
export function detectIssueReference(
  raw: string,
  selectedProvider: IssueTrackerProviderKind,
): DetectedIssueReference | null {
  const fromUrl = detectIssueUrl(raw);
  if (fromUrl) return fromUrl;

  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_ISSUE_REF_CHARS || hasControlChars(trimmed)) {
    return null;
  }

  if (selectedProvider === "linear" || selectedProvider === "jira") {
    if (ALPHA_ISSUE_KEY_RE.test(trimmed)) {
      const key = trimmed.toUpperCase();
      return {
        provider: selectedProvider,
        key,
        project: key.split("-")[0],
        source: "key",
      };
    }
    return null;
  }

  const bareNumber = trimmed.startsWith("#") ? trimmed.slice(1) : trimmed;
  if (POSITIVE_INT_RE.test(bareNumber)) {
    return {
      provider: selectedProvider,
      key: `#${bareNumber}`,
      source: "key",
    };
  }

  const hashIdx = trimmed.lastIndexOf("#");
  if (hashIdx > 0) {
    const project = trimmed.slice(0, hashIdx);
    const num = trimmed.slice(hashIdx + 1);
    const parts = project.split("/");
    if (parts.length >= 2 && parts.every(isRepoSegment) && POSITIVE_INT_RE.test(num)) {
      return {
        provider: selectedProvider,
        key: `#${num}`,
        project,
        source: "key",
      };
    }
  }

  return null;
}
