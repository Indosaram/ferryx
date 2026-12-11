import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type {
  AccountProvider,
  AgentAccountProfile,
  AgentAccountsView,
  QuotaSnapshot,
  QuotaStatus,
  UpsertAccountRequest,
} from "../../lib/agentAccounts";
import { AGENT_ACCOUNT_LAST_USED_STORAGE_KEY } from "../../lib/storageKeys";
import { AgentAccountPicker } from "../AgentAccountPicker";
import { AgentAccountsSection } from "./AgentAccountsSection";

afterEach(() => {
  cleanup();
});

const NOW = 1_700_000_000_000;
const UPSERT_KEYS = ["id", "provider", "label", "enabled", "claudeUsageProbeOptIn"];

function quota(status: QuotaStatus, fiveHour: number | null = null, weekly: number | null = null): QuotaSnapshot {
  return { fiveHourRemainingPct: fiveHour, weeklyRemainingPct: weekly, resetsAtMs: null, weeklyResetsAtMs: null, sampledAtMs: NOW, status };
}

function profile(id: string, overrides: Partial<AgentAccountProfile> = {}): AgentAccountProfile {
  return {
    id,
    provider: "codex",
    label: id,
    enabled: true,
    claudeUsageProbeOptIn: false,
    homeDirName: id,
    createdAtMs: 1,
    lastQuota: null,
    quotaBlockedUntilMs: null,
    ...overrides,
  };
}

function fakeApi(view: AgentAccountsView) {
  const existing = (id: string) => view.profiles.find((entry) => entry.id === id);
  return {
    list: vi.fn(async () => view),
    upsert: vi.fn(async (request: UpsertAccountRequest) => {
      const base = existing(request.id) ?? profile(request.id, { provider: request.provider });
      return {
        ...base,
        ...(request.label === undefined ? {} : { label: request.label }),
        ...(request.claudeUsageProbeOptIn === undefined ? {} : { claudeUsageProbeOptIn: request.claudeUsageProbeOptIn }),
      };
    }),
    remove: vi.fn(async () => true),
    setChain: vi.fn(async (_provider: AccountProvider, ids: readonly string[]) => [...ids]),
    probeNow: vi.fn(async () => quota({ state: "fresh" }, 64, 90)),
    toggle: vi.fn(async (accountId: string, enabled: boolean) => ({ ...existing(accountId)!, enabled })),
  };
}

const view: AgentAccountsView = {
  profiles: [
    profile("claude-main", { provider: "claude", label: "Claude Main" }),
    profile("codex-zero", { label: "Codex Zero", lastQuota: quota({ state: "fresh" }, 0, 40) }),
    profile("codex-stale", { label: "Codex Stale", lastQuota: quota({ state: "stale" }, 0, 0) }),
    profile("codex-off", { label: "Codex Off", lastQuota: quota({ state: "probeDisabled" }) }),
    profile("codex-blocked", { label: "Codex Blocked", lastQuota: quota({ state: "probeBlocked", reason: "INTERACTIVE_PROMPT_REQUIRED" }, 0, 0) }),
    profile("codex-error", { label: "Codex Error", lastQuota: quota({ state: "probeError", code: "PROBE_TIMEOUT" }) }),
  ],
  fallbackChains: {},
};

function card(id: string): HTMLElement {
  const element = screen.getAllByTestId("agent-account-profile").find((entry) => entry.dataset.accountId === id);
  if (!element) throw new Error(`no profile card ${id}`);
  return element;
}

describe("AgentAccountsSection", () => {
  it("keeps Unknown, Stale and probe states distinct from a real 0% reading", async () => {
    render(<AgentAccountsSection api={fakeApi(view)} now={() => NOW} />);
    await screen.findAllByTestId("agent-account-profile");

    const badge = (id: string) => within(card(id)).getByTestId("quota-badge");
    expect(badge("claude-main")).toHaveAttribute("data-kind", "unknown");
    expect(badge("claude-main")).toHaveTextContent("Unknown");
    expect(badge("codex-zero")).toHaveAttribute("data-kind", "fresh");
    expect(badge("codex-stale")).toHaveAttribute("data-kind", "stale");
    expect(badge("codex-off")).toHaveTextContent("Probe disabled");
    expect(badge("codex-blocked")).toHaveTextContent("Probe blocked · INTERACTIVE_PROMPT_REQUIRED");
    expect(badge("codex-error")).toHaveTextContent("Probe error · PROBE_TIMEOUT");

    expect(within(card("codex-zero")).getByTestId("quota-five-hour")).toHaveTextContent("0%");
    expect(within(card("codex-zero")).getByTestId("quota-weekly")).toHaveTextContent("40%");
    for (const id of ["claude-main", "codex-stale", "codex-off", "codex-blocked", "codex-error"]) {
      expect(within(card(id)).getByTestId("quota-five-hour")).toHaveTextContent("—");
      expect(within(card(id)).getByTestId("quota-weekly")).toHaveTextContent("—");
      expect(card(id)).not.toHaveTextContent("0%");
    }
    expect(within(card("codex-zero")).getByText("Exhausted")).toBeInTheDocument();
  });

  it("leaves the hidden Claude /usage probe off by default and explains the opt-in", async () => {
    const api = fakeApi(view);
    render(<AgentAccountsSection api={api} now={() => NOW} />);
    const optIn = await screen.findByRole("switch", { name: "Allow hidden Claude /usage quota probe for Claude Main" });
    expect(optIn).toHaveAttribute("aria-checked", "false");
    expect(card("claude-main")).toHaveTextContent("Off by default");
    expect(card("claude-main")).toHaveTextContent("at most once every 15 minutes");
    expect(within(card("codex-zero")).queryByRole("switch", { name: /Claude \/usage/ })).not.toBeInTheDocument();
    expect(screen.getByRole("switch", { name: "Allow hidden Claude /usage quota probe" })).toHaveAttribute("aria-checked", "false");

    await act(async () => {
      fireEvent.click(optIn);
    });
    expect(api.upsert).toHaveBeenCalledWith({ id: "claude-main", provider: "claude", claudeUsageProbeOptIn: true });
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Allow hidden Claude /usage quota probe for Claude Main" })).toHaveAttribute("aria-checked", "true"),
    );
  });

  it("adds a profile by opaque id only and refuses an id that could escape its folder", async () => {
    const api = fakeApi(view);
    render(<AgentAccountsSection api={api} now={() => NOW} />);
    await screen.findAllByTestId("agent-account-profile");

    const add = screen.getByRole("button", { name: "Add account" });
    fireEvent.change(screen.getByLabelText("Account id"), { target: { value: "../escape" } });
    expect(add).toBeDisabled();
    fireEvent.submit(screen.getByRole("form", { name: "Add account" }));
    expect(api.upsert).not.toHaveBeenCalled();

    fireEvent.change(screen.getByLabelText("Account id"), { target: { value: "claude-2" } });
    fireEvent.change(screen.getByLabelText("Label"), { target: { value: "Second" } });
    await act(async () => {
      fireEvent.click(add);
    });
    expect(api.upsert).toHaveBeenCalledWith({ id: "claude-2", provider: "claude", label: "Second", claudeUsageProbeOptIn: false });
    const request = api.upsert.mock.calls[0]![0] as Record<string, unknown>;
    expect(Object.keys(request).every((key) => UPSERT_KEYS.includes(key))).toBe(true);
    await waitFor(() => expect(card("claude-2")).toHaveTextContent("Second"));
  });

  it("refreshes a quota on demand", async () => {
    const api = fakeApi(view);
    render(<AgentAccountsSection api={api} now={() => NOW} />);
    await screen.findAllByTestId("agent-account-profile");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh quota for Codex Off" }));
    });
    expect(api.probeNow).toHaveBeenCalledWith("codex-off");
    await waitFor(() => expect(within(card("codex-off")).getByTestId("quota-badge")).toHaveAttribute("data-kind", "fresh"));
    expect(within(card("codex-off")).getByTestId("quota-five-hour")).toHaveTextContent("64%");
  });

  it("edits the owner-ordered fallback chain, empty by default", async () => {
    const api = fakeApi(view);
    render(<AgentAccountsSection api={api} now={() => NOW} />);
    await screen.findAllByTestId("agent-account-profile");

    expect(screen.getByTestId("fallback-chain-empty-codex")).toHaveTextContent("automatic account switching is off");
    expect(screen.getByTestId("fallback-chain-empty-codex")).toHaveTextContent("model pins stay unchanged");

    const chain = within(screen.getByTestId("fallback-chain-codex"));
    fireEvent.change(chain.getByLabelText("Account to add to the Codex chain"), { target: { value: "codex-stale" } });
    await act(async () => {
      fireEvent.click(chain.getByRole("button", { name: "Add to Codex chain" }));
    });
    expect(api.setChain).toHaveBeenLastCalledWith("codex", ["codex-stale"]);

    await act(async () => {
      fireEvent.click(chain.getByRole("button", { name: "Add to Codex chain" }));
    });
    expect(api.setChain).toHaveBeenLastCalledWith("codex", ["codex-stale", "codex-zero"]);

    await act(async () => {
      fireEvent.click(chain.getByRole("button", { name: "Move Codex Zero up" }));
    });
    expect(api.setChain).toHaveBeenLastCalledWith("codex", ["codex-zero", "codex-stale"]);
    await waitFor(() =>
      expect(chain.getAllByTestId("fallback-chain-item").map((item) => item.textContent)).toEqual([
        expect.stringContaining("Codex Zero"),
        expect.stringContaining("Codex Stale"),
      ]),
    );
  });

  it("shows the account error code without the raw message", async () => {
    const api = fakeApi(view);
    api.toggle.mockRejectedValue({ code: "NOT_FOUND", message: "/Users/someone/.ferryx/agent-accounts.json", details: { code: "ACCOUNT_NOT_FOUND" } });
    render(<AgentAccountsSection api={api} now={() => NOW} />);
    await screen.findAllByTestId("agent-account-profile");

    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "Enable Codex Zero" }));
    });
    const alert = await screen.findByTestId("agent-accounts-error");
    expect(alert).toHaveTextContent("ACCOUNT_NOT_FOUND");
    expect(alert).not.toHaveTextContent("/Users");
  });
});

describe("AgentAccountPicker", () => {
  function memoryStorage(initial: Record<string, string> = {}) {
    const values = new Map(Object.entries(initial));
    return {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => {
        values.set(key, value);
      },
      values,
    };
  }

  const pickerProfiles = [
    profile("x-exhausted", { label: "Exhausted", lastQuota: quota({ state: "fresh" }, 0, 0) }),
    profile("x-blocked", { label: "Blocked", quotaBlockedUntilMs: NOW + 60_000 }),
    profile("x-stale", { label: "Stale one", lastQuota: quota({ state: "stale" }, 10, 10) }),
    profile("x-disabled", { label: "Switched off", enabled: false }),
    profile("c-other", { provider: "claude", label: "Claude only" }),
  ];

  it("never disables a manual launch, whatever the quota or routing state", () => {
    const onLaunch = vi.fn();
    render(
      <AgentAccountPicker provider="codex" profiles={pickerProfiles} onLaunch={onLaunch} now={() => NOW} storage={memoryStorage()} />,
    );
    const radios = screen.getAllByRole("radio");
    expect(radios).toHaveLength(5);
    radios.forEach((radio) => expect(radio).toBeEnabled());
    expect(screen.queryByText("Claude only")).not.toBeInTheDocument();

    const statuses = screen.getAllByTestId("agent-account-status").map((badge) => badge.textContent);
    expect(statuses).toEqual(expect.arrayContaining(["Exhausted", "Auto-routing paused", "Stale", "Off for automatic routing"]));

    fireEvent.click(screen.getByRole("radio", { name: /Blocked/ }));
    const launch = screen.getByRole("button", { name: "Launch Codex" });
    expect(launch).toBeEnabled();
    fireEvent.click(launch);
    expect(onLaunch).toHaveBeenCalledWith("x-blocked");
  });

  it("remembers the last manual pick per provider", () => {
    const storage = memoryStorage({ [AGENT_ACCOUNT_LAST_USED_STORAGE_KEY]: JSON.stringify({ codex: "x-stale", claude: "c-other" }) });
    const onChange = vi.fn();
    render(<AgentAccountPicker provider="codex" profiles={pickerProfiles} onChange={onChange} now={() => NOW} storage={storage} />);
    expect(screen.getByRole("radio", { name: /Stale one/ })).toBeChecked();

    fireEvent.click(screen.getByRole("radio", { name: /Exhausted/ }));
    expect(onChange).toHaveBeenCalledWith("x-exhausted");
    expect(JSON.parse(storage.values.get(AGENT_ACCOUNT_LAST_USED_STORAGE_KEY)!)).toEqual({ codex: "x-exhausted", claude: "c-other" });
  });
});
