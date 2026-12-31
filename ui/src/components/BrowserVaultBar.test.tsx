import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserVaultBar } from "./BrowserVaultBar";
import type { VaultSavePrompt } from "../lib/browserVault";

const vault = vi.hoisted(() => ({
  onVaultSavePrompt: vi.fn(),
  saveVaultPrompt: vi.fn(),
  dismissVaultPrompt: vi.fn(),
  vaultMatchesForBrowser: vi.fn(),
  fillVaultItem: vi.fn(),
}));

vi.mock("../lib/browserVault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/browserVault")>()),
  ...vault,
}));

const match = { id: "v1", origin: "https://example.com", username: "ada", createdAt: 1, updatedAt: 2 };
let emit: (prompt: VaultSavePrompt) => void;

beforeEach(() => {
  vi.resetAllMocks();
  vault.onVaultSavePrompt.mockImplementation(async (handler: (prompt: VaultSavePrompt) => void) => {
    emit = handler;
    return () => undefined;
  });
  vault.vaultMatchesForBrowser.mockResolvedValue([]);
});
afterEach(cleanup);

const prompt = (overrides: Partial<VaultSavePrompt> = {}): VaultSavePrompt => ({
  browserId: "b1",
  promptId: "p1",
  origin: "https://example.com",
  username: "ada",
  update: false,
  ...overrides,
});

describe("BrowserVaultBar", () => {
  it("ignores save prompts for other browsers", async () => {
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt({ browserId: "other" })));
    expect(screen.queryByTestId("vault-save-prompt")).toBeNull();
  });

  it("saves a prompt by id and hides the bar", async () => {
    vault.saveVaultPrompt.mockResolvedValue(match);
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt()));
    fireEvent.click(await screen.findByTestId("vault-save-accept"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(vault.saveVaultPrompt).toHaveBeenCalledWith("p1");
  });

  it("keeps Save after a refused confirmation and saves on retry", async () => {
    vault.saveVaultPrompt
      .mockRejectedValueOnce({ code: "BROWSER_VAULT_PRESENCE_REFUSED", message: "denied" })
      .mockResolvedValueOnce(match);
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt()));
    fireEvent.click(await screen.findByTestId("vault-save-accept"));
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("BROWSER_VAULT_PRESENCE_REFUSED");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("BROWSER_VAULT_PRESENCE_REFUSED");
    fireEvent.click(screen.getByTestId("vault-save-accept"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(vault.saveVaultPrompt).toHaveBeenNthCalledWith(2, "p1");
  });

  it("disables Save and Not now while a save is waiting, and never reports its own prompt as expired", async () => {
    let finishSave: (item: typeof match) => void = () => undefined;
    vault.saveVaultPrompt.mockReturnValueOnce(new Promise((resolve) => (finishSave = resolve)));
    vault.saveVaultPrompt.mockRejectedValue({ code: "BROWSER_VAULT_PROMPT_EXPIRED", message: "gone" });
    vault.dismissVaultPrompt.mockRejectedValue({ code: "BROWSER_VAULT_PROMPT_EXPIRED", message: "gone" });
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt()));
    fireEvent.click(await screen.findByTestId("vault-save-accept"));
    expect(screen.getByTestId("vault-save-accept")).toBeDisabled();
    expect(screen.getByTestId("vault-save-dismiss")).toBeDisabled();
    fireEvent.click(screen.getByTestId("vault-save-accept"));
    fireEvent.click(screen.getByTestId("vault-save-dismiss"));
    expect(vault.saveVaultPrompt).toHaveBeenCalledTimes(1);
    expect(vault.dismissVaultPrompt).not.toHaveBeenCalled();

    await act(async () => finishSave(match));
    expect(screen.queryByTestId("vault-save-prompt")).toBeNull();
    // The same prompt arriving again (a duplicate event) is already resolved: it is not shown
    // again, so it can never come back as "This offer expired".
    act(() => emit(prompt()));
    expect(screen.queryByTestId("vault-save-prompt")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("closes an expired or rejected prompt and keeps the reason on screen", async () => {
    vault.dismissVaultPrompt.mockRejectedValue({ code: "BROWSER_VAULT_PROMPT_EXPIRED", message: "gone" });
    vault.saveVaultPrompt.mockRejectedValue({ code: "BROWSER_VAULT_INVALID_ARGUMENT", message: "too long" });
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());

    act(() => emit(prompt()));
    fireEvent.click(await screen.findByTestId("vault-save-dismiss"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(screen.getByRole("alert")).toHaveTextContent(/expired/i);
    // The host already dropped it: a repeat of the same prompt is not shown again.
    act(() => emit(prompt()));
    expect(screen.queryByTestId("vault-save-prompt")).toBeNull();

    act(() => emit(prompt({ promptId: "p2" })));
    fireEvent.click(await screen.findByTestId("vault-save-accept"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(screen.getByRole("alert")).toBeInTheDocument();
  });

  it("closes the prompt when the vault was unreachable and keeps the reason on screen", async () => {
    // The host drops the prompt on an unavailable vault, so a second Save could only fail.
    vault.saveVaultPrompt.mockRejectedValue({ code: "BROWSER_VAULT_UNAVAILABLE", message: "no keyring" });
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt()));
    fireEvent.click(await screen.findByTestId("vault-save-accept"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(screen.getByRole("alert")).toBeInTheDocument();
  });

  it("dismisses a prompt by id", async () => {
    vault.dismissVaultPrompt.mockResolvedValue(undefined);
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.onVaultSavePrompt).toHaveBeenCalled());
    act(() => emit(prompt({ update: true })));
    fireEvent.click(await screen.findByTestId("vault-save-dismiss"));
    await vi.waitFor(() => expect(screen.queryByTestId("vault-save-prompt")).toBeNull());
    expect(vault.dismissVaultPrompt).toHaveBeenCalledWith("p1");
  });

  it("shows a fill button per match and fills on click", async () => {
    vault.vaultMatchesForBrowser.mockResolvedValue([match]);
    vault.fillVaultItem.mockResolvedValue(undefined);
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    fireEvent.click(await screen.findByTestId("vault-fill"));
    await vi.waitFor(() => expect(vault.fillVaultItem).toHaveBeenCalledWith("b1", "v1"));
  });

  it("hides the offer until the url changes", async () => {
    vault.vaultMatchesForBrowser.mockResolvedValue([match]);
    const { rerender } = render(<BrowserVaultBar browserId="b1" url="https://example.com/a" loading={false} />);
    fireEvent.click(await screen.findByTestId("vault-fill-dismiss"));
    expect(screen.queryByTestId("vault-fill-offer")).toBeNull();
    rerender(<BrowserVaultBar browserId="b1" url="https://example.com/b" loading={false} />);
    expect(await screen.findByTestId("vault-fill-offer")).toBeInTheDocument();
  });

  it("re-queries matches when the url changes and skips non-web urls", async () => {
    const { rerender } = render(<BrowserVaultBar browserId="b1" url="https://example.com/a" loading={false} />);
    await vi.waitFor(() => expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(1));
    rerender(<BrowserVaultBar browserId="b1" url="https://example.com/b" loading={false} />);
    await vi.waitFor(() => expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(2));
    rerender(<BrowserVaultBar browserId="b1" url="about:blank" loading={false} />);
    expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(2);
  });

  it("shows readable text when filling fails", async () => {
    vault.vaultMatchesForBrowser.mockResolvedValue([match]);
    vault.fillVaultItem.mockRejectedValue({ code: "UNSUPPORTED_CAPABILITY", message: "no isolated world" });
    render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    fireEvent.click(await screen.findByTestId("vault-fill"));
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(":scope > span")).toHaveTextContent("This browser feature isn't supported here.");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("UNSUPPORTED_CAPABILITY");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("UNSUPPORTED_CAPABILITY");
  });

  it("stays silent when the password vault is unavailable", async () => {
    vault.vaultMatchesForBrowser.mockRejectedValue({ code: "BROWSER_VAULT_UNAVAILABLE", message: "no keyring" });
    const { container } = render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(1));
    await act(async () => undefined);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(container).toBeEmptyDOMElement();
  });

  it("stays silent when the tab is not open yet and asks again once its page has loaded", async () => {
    vault.vaultMatchesForBrowser
      .mockRejectedValueOnce({ code: "BROWSER_NOT_FOUND", message: "x" })
      .mockResolvedValue([match]);
    const { rerender } = render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(1));
    await act(async () => undefined);
    expect(screen.queryByRole("alert")).toBeNull();
    rerender(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={true} />);
    rerender(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    expect(await screen.findByTestId("vault-fill-offer")).toBeInTheDocument();
    expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("does not query while the page is loading", async () => {
    const { rerender } = render(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={true} />);
    expect(vault.vaultMatchesForBrowser).not.toHaveBeenCalled();
    await act(async () => undefined);
    expect(vault.vaultMatchesForBrowser).not.toHaveBeenCalled();
    rerender(<BrowserVaultBar browserId="b1" url="https://example.com/login" loading={false} />);
    await vi.waitFor(() => expect(vault.vaultMatchesForBrowser).toHaveBeenCalledTimes(1));
  });
});
