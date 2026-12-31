import React from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  isTauriRuntime: vi.fn(),
  registerProject: vi.fn(),
  listProjectRefs: vi.fn(),
  createWorktree: vi.fn(),
  previewGitHubIssue: vi.fn(),
  previewTrackerIssue: vi.fn(),
  getWorktreeSettings: vi.fn(),
  setWorktreeSettings: vi.fn(),
}));

const dialog = vi.hoisted(() => ({
  open: vi.fn(),
}));

const toasts = vi.hoisted(() => ({ error: vi.fn() }));
vi.mock("sonner", () => ({ toast: toasts }));

const appWindow = vi.hoisted(() => ({ setFocus: vi.fn() }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => appWindow }));

const remote = vi.hoisted(() => ({
  registerRemoteProject: vi.fn(),
  createRemoteWorktree: vi.fn(),
  toRegisteredProject: (r: {
    workspaceId: string;
    repoRoot: string;
    gitRoot?: string | null;
    hostId: string;
  }) => ({
    workspaceId: r.workspaceId,
    repoRoot: r.repoRoot,
    gitRoot: r.gitRoot ?? null,
    target: {
      kind: "ssh" as const,
      hostId: r.hostId,
    },
  }),
}));

const ssh = vi.hoisted(() => ({
  useSshHosts: vi.fn(),
  subscribeSshHosts: () => () => undefined,
  formatSshTarget: (host: { username?: string | null; hostname: string }) => {
    if (host.username && host.username.trim() !== "") {
      return `${host.username.trim()}@${host.hostname.trim()}`;
    }
    return host.hostname.trim();
  },
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/tauri")>();
  return { ...native, toIpcError: actual.toIpcError };
});
const directories = vi.hoisted(() => ({ listRemoteDirectories: vi.fn() }));
vi.mock("../lib/remoteDirectories", () => directories);
vi.mock("@tauri-apps/plugin-dialog", () => dialog);
vi.mock("../lib/remoteProject", () => remote);
vi.mock("../lib/sshHosts", async (importOriginal) => ({ ...await importOriginal<typeof import("../lib/sshHosts")>(), ...ssh }));

import {
  AddProjectDialog,
  AddWorktreeDialog,
  RemoveProjectDialog,
  deriveWorkspaceId,
} from "./ProjectDialogs";
import type { GitHubIssuePreview, RegisteredProject, TrackerIssuePreview } from "../lib/tauri";
import type { SshHost } from "../lib/sshHosts";
import type { RemoteDirectoryListing } from "../lib/remoteDirectories";

async function openRemotePath(path: string) {
  await act(async () => {
    fireEvent.change(screen.getByTestId("remote-repo-path-input"), { target: { value: `${path}/` } });
  });
}

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const mockHost1: SshHost = {
  id: "host-1",
  label: "Dev Server",
  hostname: "dev.internal",
  username: "ubuntu",
  port: 22,
  source: "manual",
  authMethod: "agent",
  disabled: false,
};

const mockHost2: SshHost = {
  id: "host-2",
  label: "Production",
  hostname: "prod.example.com",
  username: "deploy",
  port: 2222,
  source: "config",
  authMethod: "key",
  disabled: true,
};

afterEach(cleanup);

beforeEach(() => {
  native.isTauriRuntime.mockReset();
  native.registerProject.mockReset();
  native.listProjectRefs.mockReset();
  native.createWorktree.mockReset();
  native.previewGitHubIssue.mockReset();
  native.previewTrackerIssue.mockReset();
  native.getWorktreeSettings.mockReset();
  native.getWorktreeSettings.mockResolvedValue({
    workspaceId: "orca-lite",
    branchPrefix: "ferryx",
    worktreeDir: ".ferryx-worktrees",
    configuredPrefix: null,
    setupCommand: null,
  });
  native.setWorktreeSettings.mockReset();
  dialog.open.mockReset();
  appWindow.setFocus.mockReset();
  appWindow.setFocus.mockResolvedValue(undefined);
  remote.registerRemoteProject.mockReset();
  ssh.useSshHosts.mockReset();
  directories.listRemoteDirectories.mockReset();
  directories.listRemoteDirectories.mockImplementation(async (_host: string, path: string | null): Promise<RemoteDirectoryListing> => ({
    path: path === null ? "/home/ubuntu" : path.length > 1 ? path.replace(/\/$/, "") : path,
    parentPath: "/",
    homePath: "/home/ubuntu",
    entries: [],
    truncated: false,
  }));

  ssh.useSshHosts.mockReturnValue({
    hosts: [mockHost1],
    loading: false,
    error: null,
    refresh: vi.fn().mockResolvedValue([mockHost1]),
  });
});

describe("deriveWorkspaceId helper", () => {
  it("derives workspaceId by slugifying basename and deduplicating", () => {
    expect(deriveWorkspaceId("/Users/dev/my-project")).toBe("my-project");
    expect(deriveWorkspaceId("/Users/dev/my-project/")).toBe("my-project");
    expect(deriveWorkspaceId("/Users/dev/My Cool App 123")).toBe("My-Cool-App-123");
    expect(deriveWorkspaceId("/Users/dev/---leading-dash")).toBe("leading-dash");
    expect(deriveWorkspaceId("///")).toBe("project");

    const existing = [
      { workspaceId: "my-project", repoRoot: "/a", gitRoot: "/a" },
      { workspaceId: "my-project-2", repoRoot: "/b", gitRoot: "/b" },
    ];
    expect(deriveWorkspaceId("/Users/dev/my-project", existing)).toBe("my-project-3");
  });
});

describe("AddProjectDialog Location Chooser", () => {
  it("shows Local and Remote chooser on initial mount and makes zero native picker calls", () => {
    native.isTauriRuntime.mockReturnValue(true);
    const onClose = vi.fn();
    const onRegistered = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();
    expect(dialog.open).not.toHaveBeenCalled();
    expect(screen.getByTestId("project-type-local")).toBeInTheDocument();
    expect(screen.getByTestId("project-type-remote")).toBeInTheDocument();
  });

  it("closes dialog when Cancel button is clicked in the location chooser", () => {
    native.isTauriRuntime.mockReturnValue(true);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("add-project-cancel"));
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("preserves role='dialog' and aria-label='Add Project' across all states", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);
    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();

    // In local pending
    fireEvent.click(screen.getByTestId("project-type-local"));
    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();

    // In local confirm
    await act(async () => {
      pickerDef.resolve("/Users/dev/project");
    });
    expect(screen.getByRole("dialog", { name: "Add Project" })).toBeInTheDocument();
  });
});

describe("AddProjectDialog Local flow", () => {
  it("restores native window focus before enabling a single-click registration after folder selection", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const picker = deferred<string | null>();
    const focus = deferred<void>();
    dialog.open.mockReturnValue(picker.promise);
    appWindow.setFocus.mockReturnValue(focus.promise);
    const project = { workspaceId: "project", repoRoot: "/Users/dev/project", gitRoot: "/Users/dev/project" };
    native.registerProject.mockResolvedValue(project);
    const onRegistered = vi.fn();
    const onClose = vi.fn();
    render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);
    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => { picker.resolve(project.repoRoot); });
    expect(appWindow.setFocus).toHaveBeenCalledOnce();
    expect(screen.queryByRole("button", { name: "Add Project" })).not.toBeInTheDocument();
    await act(async () => { focus.resolve(); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add Project" })); });

    expect(native.registerProject).toHaveBeenCalledExactlyOnceWith({ workspaceId: "project", repoPath: project.repoRoot });
    expect(onRegistered).toHaveBeenCalledExactlyOnceWith(project);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("opens native picker on explicit Local click and closes dialog when cancelled (null result)", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    expect(dialog.open).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("project-type-local"));

    expect(dialog.open).toHaveBeenCalledWith({
      directory: true,
      multiple: false,
      title: "Add Project",
    });

    await act(async () => {
      pickerDef.resolve(null);
    });

    expect(onClose).toHaveBeenCalledOnce();
  });

  it("surfaces the structured IPC error reason when registration fails", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    const regDef = deferred<unknown>();
    dialog.open.mockReturnValue(pickerDef.promise);
    native.registerProject.mockReturnValue(regDef.promise);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => {
      pickerDef.resolve("/Users/dev/not-a-repo");
    });

    expect(screen.getByText("/Users/dev/not-a-repo")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    await act(async () => {
      regDef.reject({
        code: "INVALID_REPO_ROOT",
        message: "'/Users/dev/not-a-repo' is not a git repository",
        details: {},
      });
    });

    expect(screen.getByRole("alert")).toHaveTextContent("That folder isn't a valid project directory.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("'/Users/dev/not-a-repo' is not a git repository");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("shows confirmation dialog with the selected path", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => {
      pickerDef.resolve("/Users/dev/orca-project");
    });

    expect(screen.getByText("/Users/dev/orca-project")).toBeInTheDocument();
    expect(screen.getByText("Add this folder as a separate Ferryx project.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add Project" })).toBeInTheDocument();
  });

  it("submits with derived slugified id from basename and calls registerProject + onRegistered", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    const regDef = deferred<unknown>();
    dialog.open.mockReturnValue(pickerDef.promise);
    native.registerProject.mockReturnValue(regDef.promise);
    const registered = {
      workspaceId: "My-Awesome-Project",
      repoRoot: "/Users/dev/My Awesome Project",
      gitRoot: "/Users/dev/My Awesome Project",
    };
    const onRegistered = vi.fn();
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => {
      pickerDef.resolve("/Users/dev/My Awesome Project");
    });

    expect(screen.getByText("/Users/dev/My Awesome Project")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    await act(async () => {
      regDef.resolve(registered);
    });

    expect(native.registerProject).toHaveBeenCalledWith({
      workspaceId: "My-Awesome-Project",
      repoPath: "/Users/dev/My Awesome Project",
    });
    expect(onRegistered).toHaveBeenCalledWith(registered);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("appends -2 suffix when derived workspaceId conflicts with existing projects", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    const regDef = deferred<unknown>();
    dialog.open.mockReturnValue(pickerDef.promise);
    native.registerProject.mockReturnValue(regDef.promise);
    const existing = [
      {
        workspaceId: "existing-app",
        repoRoot: "/other/path/existing-app",
        gitRoot: "/other/path/existing-app",
      },
    ];
    const registered = {
      workspaceId: "existing-app-2",
      repoRoot: "/Users/dev/existing-app",
      gitRoot: "/Users/dev/existing-app",
    };
    const onRegistered = vi.fn();
    const onClose = vi.fn();

    render(<AddProjectDialog projects={existing} onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => {
      pickerDef.resolve("/Users/dev/existing-app");
    });

    expect(screen.getByText("/Users/dev/existing-app")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    await act(async () => {
      regDef.resolve(registered);
    });

    expect(native.registerProject).toHaveBeenCalledWith({
      workspaceId: "existing-app-2",
      repoPath: "/Users/dev/existing-app",
    });
    expect(onRegistered).toHaveBeenCalledWith(registered);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("keeps dialog mounted with manual form and shows error when picker is rejected", async () => {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    const regDef = deferred<unknown>();
    dialog.open.mockReturnValue(pickerDef.promise);
    native.registerProject.mockReturnValue(regDef.promise);
    const onClose = vi.fn();
    const onRegistered = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    await act(async () => {
      pickerDef.reject(new Error("Native dialog capability error"));
    });

    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't open the folder picker.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Native dialog capability error");
    expect(screen.getByLabelText("Workspace id")).toBeInTheDocument();
    expect(screen.getByLabelText("Repository path")).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
    expect(consoleSpy).toHaveBeenCalled();
    consoleSpy.mockRestore();

    fireEvent.change(screen.getByLabelText("Workspace id"), { target: { value: "manual-project" } });
    fireEvent.change(screen.getByLabelText("Repository path"), { target: { value: "/custom/path" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    await act(async () => {
      regDef.resolve({
        workspaceId: "manual-project",
        repoRoot: "/custom/path",
        gitRoot: "/custom/path",
      });
    });

    expect(native.registerProject).toHaveBeenCalledWith({
      workspaceId: "manual-project",
      repoPath: "/custom/path",
    });
    expect(onRegistered).toHaveBeenCalledWith({
      workspaceId: "manual-project",
      repoRoot: "/custom/path",
      gitRoot: "/custom/path",
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("allows retrying the native picker when navigating Back from the manual error view", async () => {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef1 = deferred<string | null>();
    const pickerDef2 = deferred<string | null>();
    dialog.open
      .mockReturnValueOnce(pickerDef1.promise)
      .mockReturnValueOnce(pickerDef2.promise);

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    // First attempt: click Local
    fireEvent.click(screen.getByTestId("project-type-local"));
    expect(dialog.open).toHaveBeenCalledTimes(1);

    // Picker fails, routing to local-manual view with error
    await act(async () => {
      pickerDef1.reject(new Error("Native picker initialization failure"));
    });

    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't open the folder picker.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Native picker initialization failure");
    consoleSpy.mockRestore();

    // Click Back to return to location chooser
    fireEvent.click(screen.getByTestId("add-project-back"));
    expect(screen.getByTestId("project-type-local")).toBeInTheDocument();

    // Second attempt: click Local again
    fireEvent.click(screen.getByTestId("project-type-local"));

    // Guard must have been released upon settlement, invoking the picker a second time
    expect(dialog.open).toHaveBeenCalledTimes(2);

    // Second attempt succeeds
    await act(async () => {
      pickerDef2.resolve("/Users/dev/retried-project");
    });

    expect(screen.getByText("/Users/dev/retried-project")).toBeInTheDocument();
  });

  it("shows confirmation dialog after selection under StrictMode double-mounted effects", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);
    const onClose = vi.fn();

    render(
      <React.StrictMode>
        <AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />
      </React.StrictMode>,
    );

    fireEvent.click(screen.getByTestId("project-type-local"));
    expect(dialog.open).toHaveBeenCalledTimes(1);

    await act(async () => {
      pickerDef.resolve("/Users/dev/strict-mode-project");
    });

    expect(screen.getByText("/Users/dev/strict-mode-project")).toBeInTheDocument();
  });

  it("keeps a dialog surface mounted while the native picker is still pending", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    const pending = screen.getByRole("dialog", { name: "Add Project" });
    expect(pending).toHaveAttribute("aria-busy", "true");

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("does not re-invoke picker when parent re-renders with new onClose identity", () => {
    native.isTauriRuntime.mockReturnValue(true);
    const pickerDef = deferred<string | null>();
    dialog.open.mockReturnValue(pickerDef.promise);
    const onClose1 = vi.fn();

    const { rerender } = render(<AddProjectDialog onClose={onClose1} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-local"));
    expect(dialog.open).toHaveBeenCalledTimes(1);

    const onClose2 = vi.fn();
    rerender(<AddProjectDialog onClose={onClose2} onRegistered={vi.fn()} />);

    expect(dialog.open).toHaveBeenCalledTimes(1);
  });
});

describe("AddProjectDialog non-Tauri fallback flow", () => {
  it("keeps manual form in non-Tauri runtime and registers project", async () => {
    native.isTauriRuntime.mockReturnValue(false);
    const regDef = deferred<unknown>();
    native.registerProject.mockReturnValue(regDef.promise);
    const onRegistered = vi.fn();

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    expect(screen.getByLabelText("Workspace id")).toBeInTheDocument();
    expect(screen.getByLabelText("Repository path")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Workspace id"), { target: { value: "orca-lite" } });
    fireEvent.change(screen.getByLabelText("Repository path"), { target: { value: "/repo/orca-lite" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    await act(async () => {
      regDef.resolve({
        workspaceId: "orca-lite",
        repoRoot: "/repo/orca-lite",
        gitRoot: "/repo/orca-lite",
      });
    });

    expect(native.registerProject).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      repoPath: "/repo/orca-lite",
    });
    expect(onRegistered).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      repoRoot: "/repo/orca-lite",
      gitRoot: "/repo/orca-lite",
    });
  });

  it("uses neutral placeholder for workspace id input", () => {
    native.isTauriRuntime.mockReturnValue(false);
    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-local"));

    const input = screen.getByLabelText("Workspace id");
    expect(input).toHaveAttribute("placeholder", "my-project");
  });
});

describe("AddProjectDialog Remote flow", () => {
  it("keeps the settings-selected host while its inventory loads", async () => {
    ssh.useSshHosts.mockReturnValue({ hosts: [], loading: true, error: null, refresh: vi.fn() });
    const props = { initialHostId: "host-1", onClose: vi.fn(), onRegistered: vi.fn() };
    const { rerender } = render(<AddProjectDialog {...props} />);
    ssh.useSshHosts.mockReturnValue({ hosts: [mockHost1], loading: false, error: null, refresh: vi.fn() });
    await act(async () => { rerender(<AddProjectDialog {...props} />); });
    expect(directories.listRemoteDirectories).toHaveBeenCalledWith("host-1", null);
    expect(screen.getByTestId("remote-host-select")).toHaveValue("host-1");
  });

  it("navigates nested folders and registers the canonical selected path", async () => {
    const home: RemoteDirectoryListing = {
      path: "/home/ubuntu", homePath: "/home/ubuntu", parentPath: "/home", truncated: false,
      entries: [{ name: "projects", path: "/home/ubuntu/projects", hidden: false }],
    };
    directories.listRemoteDirectories.mockResolvedValueOnce(home).mockResolvedValueOnce({
      ...home, path: "/srv/projects", parentPath: "/srv",
      entries: [{ name: "My App", path: "/srv/projects/My App", hidden: false }],
    }).mockResolvedValueOnce({ ...home, path: "/srv/projects/My App", parentPath: "/srv/projects", entries: [] });
    const onRegistered = vi.fn();
    remote.registerRemoteProject.mockResolvedValue({
      workspaceId: "ssh:canonical", hostId: "host-1", repoRoot: "/srv/projects/My App", gitRoot: null,
    });
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={onRegistered} />); });
    await act(async () => { fireEvent.click(screen.getByRole("option", { name: "projects" })); });
    await act(async () => { fireEvent.click(screen.getByRole("option", { name: "My App" })); });
    await act(async () => { fireEvent.click(screen.getByTestId("add-project-confirm-remote")); });
    expect(remote.registerRemoteProject).toHaveBeenCalledWith({
      workspaceId: "My-App", hostId: "host-1", repoPath: "/srv/projects/My App",
    });
    expect(onRegistered).toHaveBeenCalledWith(expect.objectContaining({ workspaceId: "ssh:canonical" }));
  });

  it("blocks every dismissal route while a remote registration is in flight so onRegistered is not skipped", async () => {
    const registration = deferred<{ workspaceId: string; hostId: string; repoRoot: string; gitRoot: null }>();
    remote.registerRemoteProject.mockReturnValue(registration.promise);
    const onClose = vi.fn();
    const onRegistered = vi.fn();
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={onClose} onRegistered={onRegistered} />); });
    await openRemotePath("/srv/app");
    await act(async () => { fireEvent.click(screen.getByTestId("add-project-confirm-remote")); });

    expect(screen.getByRole("button", { name: "Close Add Project" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    await act(async () => { registration.resolve({ workspaceId: "ssh:app", hostId: "host-1", repoRoot: "/srv/app", gitRoot: null }); });
    expect(onRegistered).toHaveBeenCalledWith(expect.objectContaining({ workspaceId: "ssh:app" }));
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("exposes an Escape-dismissible modal dialog when idle", async () => {
    const onClose = vi.fn();
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={onClose} onRegistered={vi.fn()} />); });
    expect(screen.getByRole("dialog", { name: "Add Project" })).toHaveAttribute("aria-modal", "true");
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("ignores an older folder response after a newer keyboard navigation", async () => {
    const slow = deferred<RemoteDirectoryListing>();
    const fast = deferred<RemoteDirectoryListing>();
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={vi.fn()} />); });
    directories.listRemoteDirectories.mockReturnValueOnce(slow.promise).mockReturnValueOnce(fast.promise);
    const input = screen.getByTestId("remote-repo-path-input");
    fireEvent.change(input, { target: { value: "/slow/" } });
    expect(screen.getByTestId("add-project-confirm-remote")).toBeEnabled();
    fireEvent.change(input, { target: { value: "/fast/" } });
    const result = { path: "/fast", parentPath: "/", homePath: "/home/ubuntu", entries: [], truncated: false };
    await act(async () => { fast.resolve(result); });
    await act(async () => { slow.resolve({ ...result, path: "/slow" }); });
    expect(input).toHaveValue("/fast/");
    expect(screen.getByLabelText("Selected remote folder")).toHaveTextContent("/fast");
    expect(remote.registerRemoteProject).not.toHaveBeenCalled();
  });

  it("discards old host responses and caches when the selected host changes", async () => {
    const slow = deferred<RemoteDirectoryListing>();
    directories.listRemoteDirectories.mockReturnValueOnce(slow.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1, { ...mockHost2, disabled: false }], loading: false, error: null, refresh: vi.fn(),
    });
    render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={vi.fn()} />);
    await act(async () => {
      fireEvent.change(screen.getByTestId("remote-host-select"), { target: { value: "host-2" } });
    });
    await act(async () => {
      slow.resolve({ path: "/old-host", parentPath: "/", homePath: "/old-host", entries: [], truncated: false });
    });
    expect(directories.listRemoteDirectories).toHaveBeenCalledWith("host-2", null);
    expect(screen.getByTestId("remote-repo-path-input")).toHaveValue("/home/ubuntu");
    expect(screen.queryByText("/old-host")).not.toBeInTheDocument();
  });

  it("filters hidden folders locally and refreshes cached directory data", async () => {
    directories.listRemoteDirectories.mockResolvedValue({
      path: "/home/ubuntu", parentPath: "/home", homePath: "/home/ubuntu", truncated: true,
      entries: [
        { name: "projects", path: "/home/ubuntu/projects", hidden: false },
        { name: ".config", path: "/home/ubuntu/.config", hidden: true },
      ],
    });
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={vi.fn()} />); });
    expect(screen.queryByRole("option", { name: ".config" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("switch", { name: "Hidden folders" }));
    expect(screen.getByRole("option", { name: ".config" })).toBeInTheDocument();
    await act(async () => {
      fireEvent.change(screen.getByRole("combobox", { name: "Remote repository path" }), {
        target: { value: "/home/ubuntu/.con" },
      });
    });
    expect(screen.getByRole("option", { name: ".config" })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "projects" })).not.toBeInTheDocument();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Remote home" })); });
    expect(directories.listRemoteDirectories).toHaveBeenCalledTimes(1);
    directories.listRemoteDirectories.mockResolvedValueOnce({
      path: "/home/ubuntu", parentPath: "/home", homePath: "/home/ubuntu", truncated: false,
      entries: [{ name: "new-project", path: "/home/ubuntu/new-project", hidden: false }],
    });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Refresh folders" })); });
    expect(directories.listRemoteDirectories).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("option", { name: "new-project" })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "projects" })).not.toBeInTheDocument();
    expect(screen.queryByRole("option", { name: ".config" })).not.toBeInTheDocument();
  });

  it("invalidates cached and pending selections when the same host ID changes configuration", async () => {
    const props = { initialHostId: "host-1", onClose: vi.fn(), onRegistered: vi.fn() };
    const initial = deferred<RemoteDirectoryListing>();
    directories.listRemoteDirectories.mockReturnValueOnce(initial.promise);
    const rendered = render(<AddProjectDialog {...props} />);
    await act(async () => {
      initial.resolve({ path: "/home/ubuntu", parentPath: "/home", homePath: "/home/ubuntu", entries: [], truncated: false });
    });
    const oldRequest = deferred<RemoteDirectoryListing>();
    const newRequest = deferred<RemoteDirectoryListing>();
    directories.listRemoteDirectories.mockReturnValueOnce(oldRequest.promise).mockReturnValueOnce(newRequest.promise);
    await openRemotePath("/old-pending");
    const changedHost = { ...mockHost1, hostname: "replacement.internal" };
    ssh.useSshHosts.mockReturnValue({
      hosts: [changedHost], loading: false, error: null, refresh: vi.fn().mockResolvedValue([changedHost]),
    });
    await act(async () => { rendered.rerender(<AddProjectDialog {...props} />); });
    expect(screen.getByTestId("add-project-confirm-remote")).toBeDisabled();
    const result = { path: "/new-host", parentPath: "/", homePath: "/new-host", entries: [], truncated: false };
    await act(async () => { newRequest.resolve(result); });
    await act(async () => { oldRequest.resolve({ ...result, path: "/old-pending" }); });
    expect(directories.listRemoteDirectories).toHaveBeenCalledTimes(3);
    expect(screen.getByTestId("remote-repo-path-input")).toHaveValue("/new-host");
    expect(screen.getByLabelText("Selected remote folder")).toHaveTextContent("/new-host");
  });

  it("invalidates selection on errors and enables it only after retry succeeds", async () => {
    directories.listRemoteDirectories.mockRejectedValueOnce({ code: "IO_ERROR", message: "Permission denied" });
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={vi.fn()} />); });
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't open that folder.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Permission denied");
    expect(screen.getByTestId("add-project-confirm-remote")).toBeDisabled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry" })); });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByTestId("add-project-confirm-remote")).toBeEnabled();
  });

  it("shows the attempted child path when navigation fails and retries that path", async () => {
    const home = {
      path: "/home/ubuntu", parentPath: "/home", homePath: "/home/ubuntu", truncated: false,
      entries: [{ name: "denied", path: "/home/ubuntu/denied", hidden: false }],
    };
    directories.listRemoteDirectories.mockResolvedValueOnce(home)
      .mockRejectedValueOnce({ code: "IO_ERROR", message: "Permission denied" });
    await act(async () => { render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={vi.fn()} />); });
    await act(async () => { fireEvent.click(screen.getByRole("option", { name: "denied" })); });
    expect(screen.getByTestId("remote-repo-path-input")).toHaveValue("/home/ubuntu/denied");
    expect(screen.getByTestId("add-project-confirm-remote")).toBeDisabled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry" })); });
    expect(directories.listRemoteDirectories).toHaveBeenLastCalledWith("host-1", "/home/ubuntu/denied");
  });

  it("opens a remote folder browser after choosing SSH", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);
    await act(async () => { fireEvent.click(screen.getByTestId("project-type-remote")); });
    expect(screen.getByRole("button", { name: "Remote home" })).toBeInTheDocument();
    expect(directories.listRemoteDirectories).toHaveBeenCalledWith("host-1", null);
  });

  it("renders empty state and Settings CTA button when 0 active hosts exist and makes zero native picker calls", () => {
    native.isTauriRuntime.mockReturnValue(true);
    ssh.useSshHosts.mockReturnValue({
      hosts: [],
      loading: false,
      error: null,
      refresh: vi.fn().mockResolvedValue([]),
    });
    const onClose = vi.fn();
    const onOpenSettings = vi.fn();

    render(
      <AddProjectDialog
        onClose={onClose}
        onRegistered={vi.fn()}
        onOpenSettings={onOpenSettings}
      />,
    );

    fireEvent.click(screen.getByTestId("project-type-remote"));

    // Zero native picker calls!
    expect(dialog.open).not.toHaveBeenCalled();

    // Explanatory message and disabled submit
    expect(
      screen.getByText(/No active SSH machines found/i),
    ).toBeInTheDocument();
    expect(screen.getByTestId("add-project-confirm-remote")).toBeDisabled();

    // CTA button navigates to Settings "ssh" and closes dialog
    const cta = screen.getByTestId("configure-ssh-settings");
    expect(cta).toBeInTheDocument();

    fireEvent.click(cta);

    expect(onOpenSettings).toHaveBeenCalledWith("ssh");
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("renders empty state when all configured hosts are disabled", () => {
    native.isTauriRuntime.mockReturnValue(true);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost2], // disabled: true
      loading: false,
      error: null,
      refresh: vi.fn().mockResolvedValue([mockHost2]),
    });

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));

    expect(screen.getByText(/No active SSH machines found/i)).toBeInTheDocument();
    expect(screen.getByTestId("configure-ssh-settings")).toBeInTheDocument();
  });

  it("renders loading indicator when SSH hosts are loading", () => {
    native.isTauriRuntime.mockReturnValue(true);
    ssh.useSshHosts.mockReturnValue({
      hosts: [],
      loading: true,
      error: null,
      refresh: vi.fn().mockResolvedValue([]),
    });

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));

    expect(screen.getByText(/Loading SSH machines.../i)).toBeInTheDocument();
  });

  it("allows returning to location chooser using the Back button", () => {
    native.isTauriRuntime.mockReturnValue(true);

    render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    expect(screen.getByRole("heading", { name: "Add Remote Project" })).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("add-project-back"));
    expect(screen.getByRole("heading", { name: "Add Project" })).toBeInTheDocument();
    expect(screen.getByTestId("project-type-local")).toBeInTheDocument();
  });

  it("registers a directly typed path without a trailing separator or a browse response", async () => {
    // Given a ready SSH folder browser.
    native.isTauriRuntime.mockReturnValue(true);
    const project = { workspaceId: "ssh:typed", hostId: "host-1", repoRoot: "/srv/apps/cool-service", gitRoot: null };
    remote.registerRemoteProject.mockResolvedValue(project);
    const onRegistered = vi.fn();
    await act(async () => {
      render(<AddProjectDialog initialHostId="host-1" onClose={vi.fn()} onRegistered={onRegistered} />);
    });
    // When a full path is typed and submitted immediately.
    fireEvent.change(screen.getByTestId("remote-repo-path-input"), { target: { value: project.repoRoot } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Add this folder" })); });
    // Then registration uses the typed path without requiring directory completion.
    expect(remote.registerRemoteProject).toHaveBeenCalledWith({
      workspaceId: "cool-service", hostId: "host-1", repoPath: project.repoRoot,
    });
    expect(onRegistered).toHaveBeenCalledWith(expect.objectContaining({ repoRoot: project.repoRoot }));
  });

  it("registers remote project successfully and maps identity to RegisteredProject target { kind: 'ssh', hostId }", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const refreshDef = deferred<SshHost[]>();
    const refreshMock = vi.fn().mockReturnValue(refreshDef.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const regDef = deferred<unknown>();
    remote.registerRemoteProject.mockReturnValue(regDef.promise);
    const onRegistered = vi.fn();
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));

    const hostSelect = screen.getByTestId("remote-host-select");
    expect(hostSelect).toHaveValue("host-1");

    await openRemotePath("/srv/apps/my-repo");

    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));

    // Verifies authoritative host refresh at submit
    expect(refreshMock).toHaveBeenCalledOnce();

    await act(async () => {
      refreshDef.resolve([mockHost1]);
    });

    expect(remote.registerRemoteProject).toHaveBeenCalledWith({
      workspaceId: "my-repo",
      hostId: "host-1",
      repoPath: "/srv/apps/my-repo",
    });

    // Zero native picker or local registerProject calls
    expect(dialog.open).not.toHaveBeenCalled();
    expect(native.registerProject).not.toHaveBeenCalled();

    await act(async () => {
      regDef.resolve({
        workspaceId: "ssh:a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
        repoRoot: "/srv/apps/my-repo",
        gitRoot: "/srv/apps/my-repo",
        hostId: "host-1",
        hostLabel: "Dev Server",
      });
    });

    // Server-returned opaque identity adopted, not assuming ID equals typed slug
    expect(onRegistered).toHaveBeenCalledWith({
      workspaceId: "ssh:a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90",
      repoRoot: "/srv/apps/my-repo",
      gitRoot: "/srv/apps/my-repo",
      target: {
        kind: "ssh",
        hostId: "host-1",
      },
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("fails closed when authoritative refreshHosts fails at submit and does not call registerRemoteProject", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const refreshMock = vi.fn().mockRejectedValue(new Error("Network IPC timeout fetching hosts"));
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    await openRemotePath("/srv/apps/my-repo");

    await act(async () => {
      fireEvent.click(screen.getByTestId("add-project-confirm-remote"));
    });

    expect(refreshMock).toHaveBeenCalledOnce();
    // Must NOT call registerRemoteProject
    expect(remote.registerRemoteProject).not.toHaveBeenCalled();
    // Must display plain error from refresh failure, with raw error only in details
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't refresh SSH machines.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Network IPC timeout fetching hosts");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("clears selection when selected host is removed or disabled instead of silently retargeting to another host", () => {
    native.isTauriRuntime.mockReturnValue(true);
    let currentHosts = [mockHost1, { ...mockHost2, disabled: false }];
    const refreshMock = vi.fn().mockImplementation(async () => currentHosts);

    ssh.useSshHosts.mockReturnValue({
      hosts: currentHosts,
      loading: false,
      error: null,
      refresh: refreshMock,
    });

    const { rerender } = render(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));

    const hostSelect = screen.getByTestId("remote-host-select") as HTMLSelectElement;
    expect(hostSelect.value).toBe("host-1");

    fireEvent.change(screen.getByTestId("remote-repo-path-input"), {
      target: { value: "/srv/apps/my-repo" },
    });

    // Now host-1 is removed from inventory, leaving only host-2
    currentHosts = [{ ...mockHost2, disabled: false }];
    ssh.useSshHosts.mockReturnValue({
      hosts: currentHosts,
      loading: false,
      error: null,
      refresh: refreshMock,
    });

    // Re-render to trigger hook update
    rerender(<AddProjectDialog onClose={vi.fn()} onRegistered={vi.fn()} />);

    // Selection MUST NOT silently retarget to host-2! It must be cleared ("").
    expect(hostSelect.value).toBe("");
    expect(screen.getByTestId("add-project-confirm-remote")).toBeDisabled();

    // Verify submission is blocked and registerRemoteProject is never called for host-2
    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));
    expect(remote.registerRemoteProject).not.toHaveBeenCalled();
  });

  it("suppresses callbacks when externally unmounted while registration is in flight", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const refreshDef = deferred<SshHost[]>();
    const refreshMock = vi.fn().mockReturnValue(refreshDef.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const regDef = deferred<unknown>();
    remote.registerRemoteProject.mockReturnValue(regDef.promise);
    const onRegistered = vi.fn();
    const onClose = vi.fn();

    const { unmount } = render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    await openRemotePath("/srv/repo");

    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));

    await act(async () => {
      refreshDef.resolve([mockHost1]);
    });

    expect(remote.registerRemoteProject).toHaveBeenCalledOnce();

    // Parent externally unmounts AddProjectDialog
    unmount();

    // Now registration resolves
    await act(async () => {
      regDef.resolve({
        workspaceId: "ssh:external-unmount",
        repoRoot: "/srv/repo",
        gitRoot: null,
        hostId: "host-1",
        hostLabel: "Dev Server",
      });
    });

    // onRegistered must NOT be called
    expect(onRegistered).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("prevents stale host submission when host was removed or disabled before submit", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    // Initial inventory has mockHost1, but authoritative refresh returns empty (host deleted)
    const refreshDef = deferred<SshHost[]>();
    const refreshMock = vi.fn().mockReturnValue(refreshDef.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    await openRemotePath("/srv/apps/repo");

    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));

    expect(refreshMock).toHaveBeenCalledOnce();

    await act(async () => {
      refreshDef.resolve([]);
    });

    // Submission blocked
    expect(remote.registerRemoteProject).not.toHaveBeenCalled();
    expect(
      screen.getByText("The selected SSH machine is no longer available or has been disabled."),
    ).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("surfaces structured IPC error without closing dialog on remote registration failure", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const refreshDef = deferred<SshHost[]>();
    const refreshMock = vi.fn().mockReturnValue(refreshDef.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const regDef = deferred<unknown>();
    remote.registerRemoteProject.mockReturnValue(regDef.promise);
    const onClose = vi.fn();

    render(<AddProjectDialog onClose={onClose} onRegistered={vi.fn()} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    await openRemotePath("/srv/bad-path");

    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));

    await act(async () => {
      refreshDef.resolve([mockHost1]);
    });

    expect(remote.registerRemoteProject).toHaveBeenCalledWith({
      workspaceId: "bad-path",
      hostId: "host-1",
      repoPath: "/srv/bad-path",
    });

    await act(async () => {
      regDef.reject({
        code: "INVALID_PATH",
        message: "Remote path validation failed: directory does not exist",
        details: {},
      });
    });

    expect(screen.getByRole("alert")).toHaveTextContent("That folder wasn't found.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent(
      "Remote path validation failed: directory does not exist",
    );
    expect(onClose).not.toHaveBeenCalled();
  });

  it("prevents callbacks and state updates when remote registration resolves after dialog dismissal", async () => {
    native.isTauriRuntime.mockReturnValue(true);
    const refreshDef = deferred<SshHost[]>();
    const refreshMock = vi.fn().mockReturnValue(refreshDef.promise);
    ssh.useSshHosts.mockReturnValue({
      hosts: [mockHost1],
      loading: false,
      error: null,
      refresh: refreshMock,
    });
    const regDef = deferred<unknown>();
    remote.registerRemoteProject.mockReturnValue(regDef.promise);
    const onRegistered = vi.fn();
    const onClose = vi.fn();

    const view = render(<AddProjectDialog onClose={onClose} onRegistered={onRegistered} />);

    fireEvent.click(screen.getByTestId("project-type-remote"));
    await openRemotePath("/srv/repo");

    fireEvent.click(screen.getByTestId("add-project-confirm-remote"));

    await act(async () => {
      refreshDef.resolve([mockHost1]);
    });

    expect(remote.registerRemoteProject).toHaveBeenCalledOnce();

    // The parent unmounts the dialog while registration is in-flight (the in-dialog
    // dismissal controls are disabled while submitting).
    view.unmount();

    // Now registration resolves late
    await act(async () => {
      regDef.resolve({
        workspaceId: "ssh:late-ws",
        repoRoot: "/srv/repo",
        gitRoot: null,
        hostId: "host-1",
        hostLabel: "Dev Server",
      });
    });

    // onRegistered must NOT be called after dismissal
    expect(onRegistered).not.toHaveBeenCalled();
  });
});

describe("AddWorktreeDialog flow", () => {
  it("is a modal dialog whose Close/Cancel/Escape are blocked while creating, so onClose runs exactly once", async () => {
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: [] });
    const create = deferred<unknown>();
    native.createWorktree.mockReturnValue(create.promise);
    const onClose = vi.fn();
    await act(async () => {
      render(
        <AddWorktreeDialog
          project={{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite", gitRoot: "/repo/orca-lite" }}
          onClose={onClose}
          onCreated={vi.fn()}
        />,
      );
    });
    expect(screen.getByRole("dialog", { name: "Add Worktree" })).toHaveAttribute("aria-modal", "true");
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "feature-x" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Create Worktree" })); });

    expect(screen.getByRole("button", { name: "Close Add Worktree" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    await act(async () => { create.resolve({ workspaceId: "orca-lite", path: "/x", head: "a", branch: null, bare: false, detached: false, locked: null, prunable: null }); });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("loads local branches and tags as suggestions for the typed base ref", async () => {
    const branchesDef = deferred<unknown>();
    const createDef = deferred<unknown>();
    native.listProjectRefs.mockReturnValue(branchesDef.promise);
    native.createWorktree.mockReturnValue(createDef.promise);
    const onCreated = vi.fn();

    render(
      <AddWorktreeDialog
        project={{ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite", gitRoot: "/repo/orca-lite" }}
        onClose={vi.fn()}
        onCreated={onCreated}
      />,
    );

    expect(native.listProjectRefs).toHaveBeenCalledWith("orca-lite");

    await act(async () => {
      branchesDef.resolve({
        branches: [
          { name: "develop", isCurrent: false },
          { name: "main", isCurrent: true },
        ],
        tags: ["v1.0"],
      });
    });

    const branch = screen.getByRole("combobox", { name: "Base ref" });
    expect(branch).toHaveValue("main");
    const suggestions = Array.from(
      document.querySelectorAll<HTMLOptionElement>(`#${branch.getAttribute("list")} option`),
    ).map((option) => option.value);
    expect(suggestions).toEqual(["develop", "main", "v1.0"]);

    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "feature-ui" } });
    fireEvent.change(branch, { target: { value: "develop" } });
    fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));

    await act(async () => {
      createDef.resolve({ path: "/repo/worktrees/feature-ui" });
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: "feature-ui" },
      baseRef: "develop",
    });
    expect(onCreated).toHaveBeenCalledOnce();
  });

  it("explains that a plain folder project has no branches instead of leaving a dead dialog", () => {
    native.listProjectRefs.mockResolvedValue({ branches: [], tags: [] });

    render(
      <AddWorktreeDialog
        project={{ workspaceId: "superwiki-mail-otp", repoRoot: "/repos/superwiki", gitRoot: null }}
        onClose={vi.fn()}
        onCreated={vi.fn()}
      />,
    );

    expect(screen.getByText(/not a Git repository/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Create Worktree" })).toBeNull();
    expect(screen.getByRole("button", { name: "Close Add Worktree" })).toBeInTheDocument();
  });

  it("renders slug-only in remote mode and calls createRemoteWorktree without listing local refs", async () => {
    remote.createRemoteWorktree.mockResolvedValue({
      path: "/srv/repo/.orca-worktrees/wt-feat-remote",
      head: "abc1234",
      branch: "orca/ssh-123456/feat-remote",
      bare: false,
      detached: false,
    });
    const onCreated = vi.fn();
    const onClose = vi.fn();
    ssh.useSshHosts.mockReturnValue({ hosts: [mockHost1] });

    render(
      <AddWorktreeDialog
        project={{
          workspaceId: "ssh:opaque-hash",
          repoRoot: "/srv/repo",
          gitRoot: "/srv/repo",
          target: { kind: "ssh", hostId: "host-1" },
        }}
        onClose={onClose}
        onCreated={onCreated}
      />,
    );

    expect(native.listProjectRefs).not.toHaveBeenCalled();
    expect(screen.getByRole("heading", { name: "Add Worktree · Dev Server" })).toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Base ref" })).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Agent" })).not.toBeInTheDocument();

    const slugInput = screen.getByLabelText("Worktree slug");
    expect(slugInput).toBeInTheDocument();

    const createBtn = screen.getByRole("button", { name: "Create Worktree" });
    expect(createBtn).toBeDisabled();

    fireEvent.change(slugInput, { target: { value: "feat-remote" } });
    expect(createBtn).not.toBeDisabled();

    fireEvent.click(createBtn);

    await act(async () => {});

    expect(remote.createRemoteWorktree).toHaveBeenCalledWith({
      workspaceId: "ssh:opaque-hash",
      slug: "feat-remote",
    });
    expect(onCreated).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: "ssh:opaque-hash",
        path: "/srv/repo/.orca-worktrees/wt-feat-remote",
        head: "abc1234",
        branch: "refs/heads/orca/ssh-123456/feat-remote",
      }),
    );
    expect(onClose).toHaveBeenCalledOnce();
  });
});

describe("AddWorktreeDialog agent and typed ref", () => {
  const project: RegisteredProject = { workspaceId: "orca-lite", repoRoot: "/repo/orca-lite", gitRoot: "/repo/orca-lite" };
  const agents = [{ name: "claude" }, { name: "codex" }];
  const created = {
    workspaceId: "orca-lite",
    path: "/repo/.orca-worktrees/orca-lite/release-fix",
    head: "abc1234",
    branch: "refs/heads/orca/orca-lite/release-fix",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };

  beforeEach(() => {
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: ["v1.0"] });
    native.createWorktree.mockResolvedValue(created);
  });

  it("creates from a typed tag and hands the chosen agent to onCreated", async () => {
    const onCreated = vi.fn();
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={onCreated} agents={agents} />);
    });

    expect(screen.getByRole("combobox", { name: "Agent" })).toHaveValue("");
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Base ref" }), { target: { value: "v1.0" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), { target: { value: "claude" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: "release-fix" },
      baseRef: "v1.0",
    });
    expect(onCreated).toHaveBeenCalledWith(created, { agentId: "claude" });
  });

  it("preselects the default agent and creates from HEAD when the ref is cleared", async () => {
    const onCreated = vi.fn();
    await act(async () => {
      render(
        <AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={onCreated} agents={agents} defaultAgentId="codex" />,
      );
    });

    expect(screen.getByRole("combobox", { name: "Agent" })).toHaveValue("codex");
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Base ref" }), { target: { value: "  " } });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), { target: { value: "" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: "release-fix" },
      baseRef: null,
    });
    expect(onCreated).toHaveBeenCalledWith(created);
  });

  it("shows the backend ref error and keeps the dialog open", async () => {
    // What the daemon sends when `git rev-parse` cannot resolve the base (WorktreeError::GitError).
    native.createWorktree.mockRejectedValue({
      code: "GIT_ERROR",
      message: "Unknown ref does-not-exist",
      details: { command: "git rev-parse --verify --end-of-options does-not-exist^{commit}", stderr: "fatal: Needed a single revision", exitCode: 128 },
    });
    const onCreated = vi.fn();
    const onClose = vi.fn();
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={onClose} onCreated={onCreated} agents={agents} />);
    });

    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Base ref" }), { target: { value: "does-not-exist" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });

    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't create the worktree from that branch or ref.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Unknown ref does-not-exist");
    expect(screen.getByRole("combobox", { name: "Base ref" })).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByRole("combobox", { name: "Base ref" })).toHaveFocus();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(onCreated).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("saves a changed setup command with the configured prefix kept, before creating the worktree", async () => {
    const order: string[] = [];
    native.getWorktreeSettings.mockResolvedValue({
      workspaceId: "orca-lite",
      branchPrefix: "team",
      worktreeDir: ".ferryx-worktrees",
      configuredPrefix: "team",
      setupCommand: "make setup",
    });
    native.setWorktreeSettings.mockImplementation(async (request: { setupCommand: string | null }) => {
      order.push("save");
      return { workspaceId: "orca-lite", branchPrefix: "team", worktreeDir: ".ferryx-worktrees", configuredPrefix: "team", setupCommand: request.setupCommand };
    });
    native.createWorktree.mockImplementation(async () => {
      order.push("create");
      return created;
    });
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={vi.fn()} agents={agents} />);
    });

    const field = screen.getByRole("textbox", { name: "Setup command" });
    expect(field).toHaveValue("make setup");
    expect(screen.getByText("Runs in a terminal in every new worktree of this repository, under /bin/sh on macOS and Linux and PowerShell on Windows")).toBeInTheDocument();
    fireEvent.change(field, { target: { value: "  bun install  " } });
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });

    expect(native.setWorktreeSettings).toHaveBeenCalledExactlyOnceWith({
      workspaceId: "orca-lite",
      branchPrefix: "team",
      setupCommand: "bun install",
    });
    expect(order).toEqual(["save", "create"]);
  });

  it("does not save an unchanged setup command, and a refused one creates nothing", async () => {
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={vi.fn()} agents={agents} />);
    });
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });
    expect(native.setWorktreeSettings).not.toHaveBeenCalled();
    expect(native.createWorktree).toHaveBeenCalledOnce();

    cleanup();
    native.createWorktree.mockClear();
    native.setWorktreeSettings.mockRejectedValue({
      code: "WORKTREE_SETUP_COMMAND_INVALID",
      message: "Invalid worktree setup command: Setup command must be a single line",
    });
    const onCreated = vi.fn();
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={onCreated} agents={agents} />);
    });
    fireEvent.change(screen.getByRole("textbox", { name: "Setup command" }), { target: { value: "bun install\nbun run build" } });
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "release-fix" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree" }));
    });
    expect(screen.getByRole("alert")).toHaveTextContent("That setup command isn't valid.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("Invalid worktree setup command: Setup command must be a single line");
    expect(native.createWorktree).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
  });
});

describe("AddWorktreeDialog preview and creation failures", () => {
  const project: RegisteredProject = { workspaceId: "orca-lite", repoRoot: "/repo/orca-lite", gitRoot: "/repo/orca-lite" };
  const created = {
    workspaceId: "orca-lite", path: "/repo/orca-lite/.ferryx-worktrees/orca-lite/login", head: "abc1234",
    branch: "refs/heads/team/orca-lite/login", bare: false, detached: false, locked: null, prunable: null,
  };
  const typeSlug = (value: string) =>
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value } });
  const submit = async (name = "Create Worktree") => {
    await act(async () => { fireEvent.click(screen.getByRole("button", { name })); });
  };

  beforeEach(() => {
    toasts.error.mockReset();
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: [] });
  });

  it("shows the branch and folder from the repository's settings before anything is created", async () => {
    native.getWorktreeSettings.mockResolvedValue({
      workspaceId: "orca-lite", branchPrefix: "team", worktreeDir: ".ferryx-worktrees", configuredPrefix: "team", setupCommand: null,
    });
    await act(async () => { render(<AddWorktreeDialog project={project} onClose={vi.fn()} onCreated={vi.fn()} />); });
    expect(screen.queryByRole("group", { name: "Worktree preview" })).toBeNull();

    typeSlug(" login ");

    expect(screen.getByRole("group", { name: "Worktree preview" })).toBeInTheDocument();
    expect(screen.getByTestId("worktree-preview-branch")).toHaveTextContent(/^team\/orca-lite\/login$/);
    expect(screen.getByTestId("worktree-preview-folder")).toHaveTextContent(/^\/repo\/orca-lite\/\.ferryx-worktrees\/orca-lite\/login$/);
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("previews a Windows folder with its own separators", async () => {
    await act(async () => {
      render(<AddWorktreeDialog project={{ ...project, repoRoot: "C:\\code\\app" }} onClose={vi.fn()} onCreated={vi.fn()} />);
    });
    typeSlug("fix/login");
    expect(screen.getByTestId("worktree-preview-branch").textContent).toBe("ferryx/orca-lite/fix/login");
    expect(screen.getByTestId("worktree-preview-folder").textContent).toBe("C:\\code\\app\\.ferryx-worktrees\\orca-lite\\fix\\login");
  });

  it("previews only the part it knows for a remote project", async () => {
    ssh.useSshHosts.mockReturnValue({ hosts: [mockHost1] });
    render(
      <AddWorktreeDialog
        project={{ workspaceId: "ssh:abc", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "host-1" } }}
        onClose={vi.fn()}
        onCreated={vi.fn()}
      />,
    );
    typeSlug("login");
    expect(screen.getByTestId("worktree-preview-branch").textContent).toBe("\u2026/login");
    expect(screen.getByTestId("worktree-preview-folder").textContent).toBe("/srv/repo/\u2026/login");
    expect(screen.getByRole("group", { name: "Worktree preview" })).toHaveTextContent("Dev Server");
  });

  it.each([
    ["a taken branch", { code: "WORKTREE_ALREADY_EXISTS", message: "exists", details: { branch: "ferryx/orca-lite/login" } }, "ferryx/orca-lite/login"],
    ["an unusable name", { code: "INVALID_NAMESPACE", message: "invalid", details: { reason: "slug contains invalid character ' '" } }, "That name can't be used"],
  ])("points at the name field for %s and clears once it is edited", async (_case, error, text) => {
    native.createWorktree.mockRejectedValue(error);
    const onClose = vi.fn();
    await act(async () => { render(<AddWorktreeDialog project={project} onClose={onClose} onCreated={vi.fn()} />); });
    typeSlug("login");
    await submit();

    const field = screen.getByLabelText("Worktree slug");
    expect(screen.getByRole("alert")).toHaveTextContent(text);
    expect(field).toHaveAttribute("aria-invalid", "true");
    expect(field).toHaveFocus();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    typeSlug("login-2");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(field).not.toHaveAttribute("aria-invalid");
  });

  it("offers a retry of the same request when no field is at fault", async () => {
    native.createWorktree
      .mockRejectedValueOnce({ code: "GIT_ERROR", message: "disk full", details: { command: "git worktree add", stderr: "disk full", exitCode: 128 } })
      .mockResolvedValueOnce(created);
    const onCreated = vi.fn();
    const onClose = vi.fn();
    await act(async () => { render(<AddWorktreeDialog project={project} onClose={onClose} onCreated={onCreated} />); });
    typeSlug("login");
    await submit();
    expect(screen.getByRole("alert")).toHaveTextContent("Git couldn't create the worktree.");
    expect(screen.getByLabelText("Worktree slug")).not.toHaveAttribute("aria-invalid");

    await submit("Try again");

    expect(native.createWorktree).toHaveBeenCalledTimes(2);
    expect(native.createWorktree.mock.calls[1]).toEqual(native.createWorktree.mock.calls[0]);
    expect(onCreated).toHaveBeenCalledExactlyOnceWith(created);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("does not report a created worktree that failed to open as a failed creation", async () => {
    native.createWorktree.mockResolvedValue(created);
    const onClose = vi.fn();
    await act(async () => {
      render(<AddWorktreeDialog project={project} onClose={onClose} onCreated={vi.fn().mockRejectedValue(new Error("pty"))} />);
    });
    typeSlug("login");
    await submit();
    expect(toasts.error).toHaveBeenCalledOnce();
    expect(toasts.error.mock.calls[0][0]).toContain("The worktree was created");
    expect(onClose).toHaveBeenCalledOnce();
  });
});

describe("AddWorktreeDialog GitHub issue intake", () => {
  const issueProject: RegisteredProject = {
    workspaceId: "orca-lite",
    repoRoot: "/repo/orca-lite",
    gitRoot: "/repo/orca-lite",
  };

  const preview: GitHubIssuePreview = {
    number: 12,
    title: "Parser drops trailing tokens",
    url: "https://github.com/acme/widgets/issues/12",
    body: "<img src=x onerror=alert(1)>\nSteps to reproduce",
    bodyTruncated: false,
    repository: "acme/widgets",
    suggestedSlug: "issue-12-parser-drops-trailing",
  };

  function setClipboard(writeText: ((text: string) => Promise<void>) | null) {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: writeText ? { writeText } : undefined,
    });
  }

  function setExecCommand(execCommand: (() => boolean) | null) {
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      value: execCommand ?? undefined,
    });
  }

  async function renderWithLoadedIssue(options: {
    onCreated?: (worktree: unknown) => void | Promise<void>;
    onClose?: () => void;
  } = {}) {
    native.listProjectRefs.mockResolvedValue({
      branches: [
        { name: "develop", isCurrent: false },
        { name: "main", isCurrent: true },
      ],
      tags: [],
    });
    render(
      <AddWorktreeDialog
        project={issueProject}
        onClose={options.onClose ?? vi.fn()}
        onCreated={options.onCreated ?? vi.fn()}
      />,
    );
    await act(async () => {});
    fireEvent.change(screen.getByLabelText("GitHub issue"), { target: { value: "12" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load issue" }));
    });
  }

  afterEach(() => {
    setClipboard(null);
    setExecCommand(null);
  });

  it("previews the issue as inert text and proposes an editable slug", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);

    await renderWithLoadedIssue();

    expect(native.previewGitHubIssue).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      issueRef: "12",
    });
    expect(screen.getByLabelText("Issue preview")).toBeInTheDocument();
    expect(screen.getByText("Parser drops trailing tokens")).toBeInTheDocument();
    expect(screen.getByText("https://github.com/acme/widgets/issues/12")).toBeInTheDocument();
    expect(screen.getByText(/onerror=alert\(1\)/)).toBeInTheDocument();
    // Inert preview: the URL is text, never a link, and markup stays literal.
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.getByLabelText("Worktree slug")).toHaveValue(preview.suggestedSlug);
    expect(screen.getByRole("button", { name: "Create Worktree from Issue #12" })).toBeInTheDocument();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("loads the issue on Enter without submitting an existing worktree slug", async () => {
    native.listProjectRefs.mockResolvedValue({ branches: [{ name: "main", isCurrent: true }], tags: [] });
    native.previewGitHubIssue.mockResolvedValue(preview);
    const onCreated = vi.fn();
    const onClose = vi.fn();
    render(<AddWorktreeDialog project={issueProject} onClose={onClose} onCreated={onCreated} />);
    await act(async () => {});
    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "existing-slug" } });
    const input = screen.getByLabelText("GitHub issue");
    fireEvent.change(input, { target: { value: "12" } });
    const form = screen.getByRole("form", { name: "Add Worktree" });
    const onSubmit = vi.fn();
    form.addEventListener("submit", onSubmit);

    let defaultAllowed = true;
    await act(async () => {
      defaultAllowed = fireEvent.keyDown(input, { key: "Enter", code: "Enter" });
      // JSDOM does not perform implicit form submission for keyboard events.
      // Model the browser default only if the input did not prevent it.
      if (defaultAllowed) fireEvent.submit(form);
    });

    expect(defaultAllowed).toBe(false);
    expect(native.previewGitHubIssue).toHaveBeenCalledExactlyOnceWith({
      workspaceId: "orca-lite",
      issueRef: "12",
    });
    expect(screen.getByLabelText("Issue preview")).toBeInTheDocument();
    expect(onSubmit).not.toHaveBeenCalled();
    expect(native.createWorktree).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("creates the worktree from the edited slug on the retained base branch", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    native.createWorktree.mockResolvedValue({ path: "/repo/.orca-worktrees/wt-custom" });

    await renderWithLoadedIssue();

    fireEvent.change(screen.getByLabelText("Worktree slug"), { target: { value: "custom-slug" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Base ref" }), { target: { value: "develop" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree from Issue #12" }));
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: "custom-slug" },
      baseRef: "develop",
    });
  });

  it("cancels without creating a worktree after a preview", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    const onClose = vi.fn();

    await renderWithLoadedIssue({ onClose });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));

    expect(onClose).toHaveBeenCalledOnce();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("submits once when the confirm button is clicked twice", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    const createDef = deferred<unknown>();
    native.createWorktree.mockReturnValue(createDef.promise);
    const onCreated = vi.fn();

    await renderWithLoadedIssue({ onCreated });
    const confirm = screen.getByRole("button", { name: "Create Worktree from Issue #12" });
    await act(async () => {
      fireEvent.click(confirm);
      fireEvent.click(confirm);
    });

    expect(native.createWorktree).toHaveBeenCalledOnce();
    await act(async () => {
      createDef.resolve({ path: "/repo/.orca-worktrees/wt-issue-12" });
    });
    expect(onCreated).toHaveBeenCalledOnce();
  });

  it("keeps the dialog open and reports a structured creation failure", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    native.createWorktree.mockRejectedValue({
      code: "WORKTREE_ALREADY_EXISTS",
      message: "That worktree already exists.",
    });
    const onCreated = vi.fn();
    const onClose = vi.fn();

    await renderWithLoadedIssue({ onCreated, onClose });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree from Issue #12" }));
    });

    expect(screen.getByText("That worktree already exists.")).toBeInTheDocument();
    expect(onCreated).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Create Worktree from Issue #12" })).not.toBeDisabled();
  });

  it("hands the created worktree to the existing onCreated flow and closes", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    const worktree = {
      workspaceId: "orca-lite",
      path: "/repo/.orca-worktrees/wt-issue-12",
      head: "abc1234",
      branch: "refs/heads/orca/orca-lite/issue-12-parser-drops-trailing",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    native.createWorktree.mockResolvedValue(worktree);
    const onCreated = vi.fn().mockResolvedValue(undefined);
    const onClose = vi.fn();

    await renderWithLoadedIssue({ onCreated, onClose });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree from Issue #12" }));
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: preview.suggestedSlug },
      baseRef: "main",
    });
    expect(onCreated).toHaveBeenCalledWith(worktree);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("copies the issue context only when the user asks for it", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    const writeText = vi.fn().mockResolvedValue(undefined);
    setClipboard(writeText);

    await renderWithLoadedIssue();
    expect(writeText).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy issue context" }));
    });

    expect(writeText).toHaveBeenCalledOnce();
    const copied = writeText.mock.calls[0][0] as string;
    expect(copied).toContain("Issue #12: Parser drops trailing tokens");
    expect(copied).toContain("https://github.com/acme/widgets/issues/12");
    expect(copied).toContain("Steps to reproduce");
    expect(screen.getByText(/Paste it into the new pane/)).toBeInTheDocument();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("reports a clipboard failure instead of dropping the copy action", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);
    const writeText = vi.fn().mockRejectedValue(new Error("denied"));
    const execCommand = vi.fn().mockReturnValue(false);
    setClipboard(writeText);
    setExecCommand(execCommand);

    await renderWithLoadedIssue();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy issue context" }));
    });

    expect(writeText).toHaveBeenCalledOnce();
    expect(screen.getByText(/Could not copy the issue context/)).toBeInTheDocument();
    expect(screen.queryByText(/Paste it into the new pane/)).toBeNull();
    expect(screen.getByLabelText("Issue preview")).toBeInTheDocument();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("surfaces a structured intake failure and leaves the create flow alone", async () => {
    native.previewGitHubIssue.mockRejectedValue({
      code: "CLI_EXECUTABLE_NOT_FOUND",
      message: "The GitHub CLI (gh) was not found. Install it and run `gh auth login`.",
    });

    await renderWithLoadedIssue();

    expect(screen.getByRole("alert")).toHaveTextContent(/GitHub CLI \(gh\) wasn't found/);
    expect(screen.getByTestId("error-detail")).toHaveTextContent("CLI_EXECUTABLE_NOT_FOUND");
    expect(screen.queryByLabelText("Issue preview")).toBeNull();
    expect(screen.queryByRole("button", { name: /Copy issue context/ })).toBeNull();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("drops a stale preview when the reference is edited", async () => {
    native.previewGitHubIssue.mockResolvedValue(preview);

    await renderWithLoadedIssue();
    expect(screen.getByLabelText("Issue preview")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("GitHub issue"), { target: { value: "13" } });

    expect(screen.queryByLabelText("Issue preview")).toBeNull();
    expect(screen.getByRole("button", { name: "Create Worktree" })).toBeInTheDocument();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("ignores a preview that resolves after the reference was edited", async () => {
    const inFlight = deferred<GitHubIssuePreview>();
    native.previewGitHubIssue.mockReturnValueOnce(inFlight.promise);

    await renderWithLoadedIssue();
    expect(native.previewGitHubIssue).toHaveBeenCalledOnce();

    fireEvent.change(screen.getByLabelText("GitHub issue"), { target: { value: "13" } });
    await act(async () => {
      inFlight.resolve(preview);
    });

    // The late answer belongs to issue 12, which the field no longer names.
    expect(screen.queryByLabelText("Issue preview")).toBeNull();
    expect(screen.getByLabelText("Worktree slug")).toHaveValue("");
    expect(screen.getByRole("button", { name: "Load issue" })).not.toBeDisabled();
    expect(screen.getByRole("button", { name: "Create Worktree" })).toBeInTheDocument();
    expect(native.createWorktree).not.toHaveBeenCalled();
  });

  it("does not offer issue intake for a remote project", async () => {
    ssh.useSshHosts.mockReturnValue({ hosts: [mockHost1] });

    render(
      <AddWorktreeDialog
        project={{
          workspaceId: "ssh:opaque-hash",
          repoRoot: "/srv/repo",
          gitRoot: "/srv/repo",
          target: { kind: "ssh", hostId: "host-1" },
        }}
        onClose={vi.fn()}
        onCreated={vi.fn()}
      />,
    );

    expect(screen.queryByLabelText("GitHub issue")).toBeNull();
    expect(native.previewGitHubIssue).not.toHaveBeenCalled();
  });
});

describe("AddWorktreeDialog multi-provider issue tracker intake", () => {
  const issueProject: RegisteredProject = {
    workspaceId: "orca-lite",
    repoRoot: "/repo/orca-lite",
    gitRoot: "/repo/orca-lite",
  };

  async function renderDialog(options: {
    onCreated?: (worktree: unknown) => void | Promise<void>;
    onClose?: () => void;
  } = {}) {
    native.listProjectRefs.mockResolvedValue({
      branches: [{ name: "main", isCurrent: true }],
      tags: [],
    });
    render(
      <AddWorktreeDialog
        project={issueProject}
        onClose={options.onClose ?? vi.fn()}
        onCreated={options.onCreated ?? vi.fn()}
      />,
    );
    await act(async () => {});
  }

  it("offers GitHub, Linear, GitLab, and Jira in the provider selector", async () => {
    await renderDialog();

    const selector = screen.getByLabelText("Issue tracker provider") as HTMLSelectElement;
    expect(selector.value).toBe("github");
    expect(Array.from(selector.options).map((opt) => opt.value)).toEqual([
      "github",
      "linear",
      "gitlab",
      "jira",
    ]);

    fireEvent.change(selector, { target: { value: "linear" } });
    expect(screen.getByLabelText("Linear issue")).toBeInTheDocument();

    fireEvent.change(selector, { target: { value: "gitlab" } });
    expect(screen.getByLabelText("GitLab issue")).toBeInTheDocument();

    fireEvent.change(selector, { target: { value: "jira" } });
    expect(screen.getByLabelText("Jira issue")).toBeInTheDocument();
  });

  it("auto-detects a pasted Linear URL, loads preview, and creates a worktree", async () => {
    const linearPreview: TrackerIssuePreview = {
      provider: "linear",
      id: "lin-uuid-1",
      key: "ENG-123",
      title: "Fix auth",
      body: "Refresh token race condition",
      bodyTruncated: false,
      url: "https://linear.app/acme/issue/ENG-123/fix-auth",
      state: "In Progress",
      labels: ["bug", "auth"],
      assignee: "Ada",
      suggestedBranchSlug: "lin-eng-123-fix-auth",
    };
    native.previewTrackerIssue.mockResolvedValue(linearPreview);
    native.createWorktree.mockResolvedValue({ path: "/repo/.ferryx-worktrees/orca-lite/lin-eng-123-fix-auth" });

    const onCreated = vi.fn();
    await renderDialog({ onCreated });

    fireEvent.change(screen.getByLabelText("GitHub issue"), {
      target: { value: "https://linear.app/acme/issue/ENG-123/fix-auth" },
    });

    // Provider selector auto-switches to Linear and shows detected key.
    expect(screen.getByLabelText("Issue tracker provider")).toHaveValue("linear");
    expect(screen.getByLabelText("Linear issue")).toBeInTheDocument();
    expect(screen.getByTestId("detected-issue-ref")).toHaveTextContent("Detected Linear · ENG-123");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load issue" }));
    });

    expect(native.previewGitHubIssue).not.toHaveBeenCalled();
    expect(native.previewTrackerIssue).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      provider: "linear",
      issueRef: "https://linear.app/acme/issue/ENG-123/fix-auth",
    });
    expect(screen.getByLabelText("Issue preview")).toBeInTheDocument();
    expect(screen.getByText("In Progress")).toBeInTheDocument();
    expect(screen.getByText("auth")).toBeInTheDocument();
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.getByLabelText("Worktree slug")).toHaveValue("lin-eng-123-fix-auth");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Create Worktree from Issue ENG-123" }));
    });

    expect(native.createWorktree).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      worktree: { wsId: "orca-lite", slug: "lin-eng-123-fix-auth" },
      baseRef: "main",
    });
    expect(onCreated).toHaveBeenCalledOnce();
  });

  it("auto-detects self-hosted GitLab and Jira URLs and switches back to GitHub on GitHub URLs", async () => {
    const gitlabPreview: TrackerIssuePreview = {
      provider: "gitlab",
      id: "4200",
      key: "#42",
      title: "Fix race",
      body: "Self-hosted GitLab issue",
      bodyTruncated: false,
      url: "https://git.corp.internal/platform/api/-/issues/42",
      state: "opened",
      labels: ["daemon"],
      assignee: null,
      suggestedBranchSlug: "gl-42-fix-race",
    };
    const jiraPreview: TrackerIssuePreview = {
      provider: "jira",
      id: "10099",
      key: "PROJ-99",
      title: "Add SSO",
      body: "Support OIDC login",
      bodyTruncated: false,
      url: "https://acme.atlassian.net/browse/PROJ-99",
      state: "To Do",
      labels: ["sso"],
      assignee: "Linus",
      suggestedBranchSlug: "jira-proj-99-add-sso",
    };
    native.previewTrackerIssue
      .mockResolvedValueOnce(gitlabPreview)
      .mockResolvedValueOnce(jiraPreview);

    await renderDialog();

    // 1. Self-hosted GitLab URL
    fireEvent.change(screen.getByLabelText("GitHub issue"), {
      target: { value: "https://git.corp.internal/platform/api/-/issues/42" },
    });
    expect(screen.getByLabelText("Issue tracker provider")).toHaveValue("gitlab");
    expect(screen.getByTestId("detected-issue-ref")).toHaveTextContent("Detected GitLab · #42");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load issue" }));
    });
    expect(native.previewTrackerIssue).toHaveBeenCalledWith({
      workspaceId: "orca-lite",
      provider: "gitlab",
      issueRef: "https://git.corp.internal/platform/api/-/issues/42",
    });
    expect(screen.getByLabelText("Worktree slug")).toHaveValue("gl-42-fix-race");

    // 2. Jira Cloud URL
    fireEvent.change(screen.getByLabelText("GitLab issue"), {
      target: { value: "https://acme.atlassian.net/browse/PROJ-99" },
    });
    expect(screen.getByLabelText("Issue tracker provider")).toHaveValue("jira");
    expect(screen.getByTestId("detected-issue-ref")).toHaveTextContent("Detected Jira · PROJ-99");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load issue" }));
    });
    expect(native.previewTrackerIssue).toHaveBeenLastCalledWith({
      workspaceId: "orca-lite",
      provider: "jira",
      issueRef: "https://acme.atlassian.net/browse/PROJ-99",
    });
    expect(screen.getByLabelText("Worktree slug")).toHaveValue("jira-proj-99-add-sso");
    expect(screen.getByRole("button", { name: "Create Worktree from Issue PROJ-99" })).toBeInTheDocument();

    // 3. GitHub URL switches back to GitHub
    fireEvent.change(screen.getByLabelText("Jira issue"), {
      target: { value: "https://github.com/acme/widgets/issues/12" },
    });
    expect(screen.getByLabelText("Issue tracker provider")).toHaveValue("github");
    expect(screen.getByTestId("detected-issue-ref")).toHaveTextContent("Detected GitHub · #12");
  });

  it("shows provider-specific authentication guidance on unauthorized tracker errors", async () => {
    native.previewTrackerIssue.mockRejectedValue({
      code: "UNAUTHORIZED",
      message: "Linear rejected credentials (HTTP 401)",
    });

    await renderDialog();

    fireEvent.change(screen.getByLabelText("Issue tracker provider"), {
      target: { value: "linear" },
    });
    fireEvent.change(screen.getByLabelText("Linear issue"), {
      target: { value: "ENG-123" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load issue" }));
    });

    expect(screen.getByRole("alert")).toHaveTextContent(
      /Couldn't authenticate with Linear\. Check your ferryx-vault item or tracker secret\./,
    );
    expect(screen.queryByLabelText("Issue preview")).toBeNull();
  });
});

describe("RemoveProjectDialog flow", () => {
  it("renders remote folder and configured SSH host label for remote project while preserving backend removal", () => {
    const onClose = vi.fn();
    const onConfirm = vi.fn();
    const project: RegisteredProject = {
      workspaceId: "ssh:8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918",
      repoRoot: "/srv/apps/my-service",
      gitRoot: "/srv/apps/my-service",
      target: { kind: "ssh", hostId: "host-1" },
    };

    render(<RemoveProjectDialog project={project} onClose={onClose} onConfirm={onConfirm} />);

    expect(screen.getByRole("dialog", { name: "Remove Project" })).toBeInTheDocument();
    // Must NOT render raw opaque workspace ID
    expect(
      screen.queryByText("ssh:8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918"),
    ).toBeNull();
    // Must render remote folder + host label (from mockHost1: label is "Dev Server")
    expect(screen.getByText("my-service (Dev Server)")).toBeInTheDocument();
    expect(screen.getByText("/srv/apps/my-service")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Remove Project" }));
    expect(onConfirm).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("falls back to hostId when host is not in SSH inventory for remote project", () => {
    const onClose = vi.fn();
    const onConfirm = vi.fn();
    const project: RegisteredProject = {
      workspaceId: "ssh:opaque-hash-value",
      repoRoot: "/srv/apps/legacy-repo",
      gitRoot: null,
      target: { kind: "ssh", hostId: "unknown-host-id" },
    };

    render(<RemoveProjectDialog project={project} onClose={onClose} onConfirm={onConfirm} />);

    // Must fall back to hostId when host is unknown
    expect(screen.getByText("legacy-repo (unknown-host-id)")).toBeInTheDocument();
  });

  it("renders project id, path notice, and invokes onConfirm when Remove Project is clicked", () => {
    const onClose = vi.fn();
    const onConfirm = vi.fn();
    const project = { workspaceId: "proj-remove", repoRoot: "/repos/proj-remove", gitRoot: "/repos/proj-remove" };

    render(<RemoveProjectDialog project={project} onClose={onClose} onConfirm={onConfirm} />);

    expect(screen.getByRole("dialog", { name: "Remove Project" })).toBeInTheDocument();
    expect(screen.getByText("proj-remove")).toBeInTheDocument();
    expect(screen.getByText("/repos/proj-remove")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Remove Project" }));
    expect(onConfirm).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("invokes onClose when Cancel is clicked", () => {
    const onClose = vi.fn();
    const onConfirm = vi.fn();
    const project = { workspaceId: "proj-remove", repoRoot: "/repos/proj-remove", gitRoot: null };

    render(<RemoveProjectDialog project={project} onClose={onClose} onConfirm={onConfirm} />);

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).toHaveBeenCalledOnce();
    expect(onConfirm).not.toHaveBeenCalled();
  });
});
