import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import type { SupervisorFetch } from "../remoteSupervisor";
import { PhoneSupervisorSettings, SUPERVISOR_SETTINGS_CAPABILITY } from "./PhoneSupervisorSettings";

const json = (body: unknown, status = 200) => ({ status, body: JSON.stringify(body) });
const project = (enabled: boolean) => ({
  projects: [{ projectId: "p1", name: "ferryx", repoIdentity: "owner/ferryx", enabled, items: 2 }],
});

afterEach(cleanup);

describe("PhoneSupervisorSettings", () => {
  it("reads and writes the switches and reads cron through the owner routes", async () => {
    const calls: Array<{ path: string; body: unknown }> = [];
    const fetchLike: SupervisorFetch = async (path, init) => {
      calls.push({ path, body: init?.body ? JSON.parse(init.body) : undefined });
      if (path === "/api/v1/capabilities") return json({ permission: "control", capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] });
      if (path === "/api/v1/supervisor/project-memory") return json(project(Boolean(init?.body)));
      return json({ status: 200, value: {} });
    };
    render(<PhoneSupervisorSettings fetchLike={fetchLike} />);

    const toggle = await screen.findByRole("switch");
    fireEvent.click(toggle);
    await screen.findByRole("switch", { checked: true });

    expect(calls).toContainEqual({ path: "/api/v1/supervisor/project-memory", body: { repoIdentity: "owner/ferryx", enabled: true } });
    expect(calls).toContainEqual({ path: "/api/v1/supervisor/cron", body: { method: "GET", path: "/api/cron/jobs" } });
  });

  it("calls no settings route on a computer without the capability", async () => {
    const paths: string[] = [];
    const fetchLike: SupervisorFetch = async (path) => {
      paths.push(path);
      return json({ permission: "control", capabilities: [] });
    };
    render(<PhoneSupervisorSettings fetchLike={fetchLike} />);

    await screen.findByTestId("phone-supervisor-settings-unavailable");
    expect(paths).toEqual(["/api/v1/capabilities"]);
  });

  it("shows update instructions without a desktop settings button when capabilities fail with SUPERVISOR_HOLDER_OUTDATED", async () => {
    const fetchLike: SupervisorFetch = async () =>
      json({ error: { code: "SUPERVISOR_HOLDER_OUTDATED", message: "old", details: { hostLabel: "Mini" } } }, 503);
    render(<PhoneSupervisorSettings fetchLike={fetchLike} />);

    const note = await screen.findByTestId("supervisor-reconnecting");
    expect(note).toHaveAttribute("data-action", "update");
    expect(note).toHaveTextContent("Update Ferryx on Mini.");
    expect(screen.queryByTestId("supervisor-open-machine-settings")).toBeNull();
  });
});
