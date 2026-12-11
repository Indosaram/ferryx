import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const runtime = vi.hoisted(() => ({
  mobile: false,
  invoke: vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>(),
  sealSecret: vi.fn(),
}));

vi.mock("../../lib/clientRuntime", () => ({
  isMobileCompanion: () => runtime.mobile,
  isIosCompanion: () => runtime.mobile,
  isDesktopShell: (hasTauri: boolean) => hasTauri && !runtime.mobile,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args?: Record<string, unknown>) => runtime.invoke(command, args),
  isTauri: () => runtime.mobile,
}));

vi.mock("../../remote/secretSeal", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../remote/secretSeal")>();
  return { ...actual, sealSecret: runtime.sealSecret };
});

import { SecretSealError, type SealedSecretEnvelope } from "../../remote/secretSeal";
import { SecretRequestCard } from "./SecretRequestCard";

const MACHINE_ID = "machine-1";
const PINNED_KEY = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
const OTHER_KEY = "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=";
const ENVELOPE: SealedSecretEnvelope = {
  version: 1,
  sender_ephemeral_pubkey_b64: "3p7bfXt9wbTTW2HC7OQ1Nz+DQ8hbeGdNrfx+FG+IK08=",
  nonce_b64: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX",
  ciphertext_b64: "CTut8gFw0zeLQmLhnCPV8wQ8eLJDbVEwoG+djVhM/+4mLDWrfUDWzy9H",
  aad_sha256: "ca79db953dab9803f17c6ca26274d50ffaaac7371fbaf356862d6d83325957a0",
};

function pin(attachPublicKey: string) {
  window.localStorage.setItem(
    `ferryx.account.machine_attach_key_pin.${encodeURIComponent(MACHINE_ID)}`,
    JSON.stringify({ enrollmentEpoch: "1", attachPublicKey }),
  );
}

function renderCard(machineAttachPubkeyB64 = PINNED_KEY) {
  const onShare = vi.fn<(envelope: SealedSecretEnvelope) => Promise<void>>(async () => {});
  const onDeny = vi.fn();
  render(
    <SecretRequestCard
      itemId="inbox-item-0001"
      machineId={MACHINE_ID}
      hostLabel="build-box"
      secretMeta={{ name: "GITHUB_TOKEN", ephemeralPubkeyB64: "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=", machineAttachPubkeyB64 }}
      onShare={onShare}
      onDeny={onDeny}
    />,
  );
  return { onShare, onDeny };
}

describe("SecretRequestCard", () => {
  beforeEach(() => {
    window.localStorage.clear();
    runtime.mobile = false;
  });

  afterEach(() => {
    window.localStorage.clear();
  });

  describe("browser (PWA)", () => {
    it("blocks sharing with MACHINE_KEY_MISMATCH when the request's machine key differs from the pin", () => {
      pin(PINNED_KEY);
      const { onShare } = renderCard(OTHER_KEY);
      expect(screen.getByTestId("secret-request-key-mismatch")).toHaveAttribute("data-code", "MACHINE_KEY_MISMATCH");
      expect(screen.getByLabelText("Value for GITHUB_TOKEN")).toBeDisabled();
      fireEvent.click(screen.getByRole("button", { name: "Seal and share once" }));
      expect(screen.getByRole("button", { name: "Seal and share once" })).toBeDisabled();
      expect(runtime.sealSecret).not.toHaveBeenCalled();
      expect(onShare).not.toHaveBeenCalled();
    });

    it("blocks sharing when no machine key is pinned yet", () => {
      renderCard();
      expect(screen.getByTestId("secret-request-key-mismatch")).toHaveAttribute("data-code", "MACHINE_KEY_MISMATCH");
      expect(screen.getByRole("button", { name: "Seal and share once" })).toBeDisabled();
    });

    it("seals a masked one-time entry to the pinned key, wipes the field, sends only the envelope and shows Shared", async () => {
      pin(PINNED_KEY);
      runtime.sealSecret.mockResolvedValue(ENVELOPE);
      const { onShare } = renderCard();
      const field = screen.getByLabelText("Value for GITHUB_TOKEN") as HTMLInputElement;
      expect(field).toHaveAttribute("type", "password");
      expect(field).toHaveAttribute("autocomplete", "off");
      expect(screen.getByText("Manual one-time seal (not saved in browser)")).toBeInTheDocument();

      fireEvent.change(field, { target: { value: "ferryx-golden-secret-value" } });
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Seal and share once" }));
      });

      expect(runtime.sealSecret).toHaveBeenCalledWith({
        machineAttachPubkeyB64: PINNED_KEY,
        itemId: "inbox-item-0001",
        secretName: "GITHUB_TOKEN",
        recipientEphemeralPubkeyB64: "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=",
        plaintext: "ferryx-golden-secret-value",
      });
      expect(onShare).toHaveBeenCalledWith(ENVELOPE);
      expect(await screen.findByTestId("secret-request-shared")).toHaveTextContent("Shared");
      expect(field.value).toBe("");
      expect(JSON.stringify(window.localStorage)).not.toContain("ferryx-golden-secret-value");
    });

    it("refuses with WEBCRYPTO_UNAVAILABLE, pointing to the mobile app, and sends nothing", async () => {
      pin(PINNED_KEY);
      runtime.sealSecret.mockRejectedValue(new SecretSealError("WEBCRYPTO_UNAVAILABLE", "no X25519"));
      const { onShare } = renderCard();
      fireEvent.change(screen.getByLabelText("Value for GITHUB_TOKEN"), { target: { value: "value" } });
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Seal and share once" }));
      });
      const error = await screen.findByTestId("secret-request-error");
      expect(error).toHaveAttribute("data-code", "WEBCRYPTO_UNAVAILABLE");
      expect(error).toHaveTextContent("com.ferryx.mobile");
      expect(onShare).not.toHaveBeenCalled();
      expect((screen.getByLabelText("Value for GITHUB_TOKEN") as HTMLInputElement).value).toBe("");
    });

    it("denies without sealing", () => {
      pin(PINNED_KEY);
      const { onDeny } = renderCard();
      fireEvent.click(screen.getByRole("button", { name: "Deny / Cancel" }));
      expect(onDeny).toHaveBeenCalledTimes(1);
      expect(runtime.sealSecret).not.toHaveBeenCalled();
    });
  });

  describe("native shell", () => {
    beforeEach(() => {
      runtime.mobile = true;
    });

    it("approves a saved secret with biometrics inside Rust and shows Shared", async () => {
      pin(PINNED_KEY);
      runtime.invoke.mockImplementation(async (command) => {
        if (command === "secret_list_names") return ["GITHUB_TOKEN"];
        if (command === "secret_approve_and_seal") return ENVELOPE;
        throw new Error(`unexpected command ${command}`);
      });
      const { onShare } = renderCard();
      const approve = await screen.findByRole("button", { name: "Approve with Face ID / Biometrics" });
      await waitFor(() => expect(approve).toBeEnabled());
      expect(screen.queryByLabelText("Value for GITHUB_TOKEN")).toBeNull();

      await act(async () => {
        fireEvent.click(approve);
      });

      expect(runtime.invoke).toHaveBeenCalledWith("secret_approve_and_seal", {
        itemId: "inbox-item-0001",
        secretName: "GITHUB_TOKEN",
        recipientEphemeralPubkeyB64: "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=",
        pinnedMachineAttachPubkeyB64: PINNED_KEY,
        hostLabel: "build-box",
      });
      expect(onShare).toHaveBeenCalledWith(ENVELOPE);
      expect(await screen.findByTestId("secret-request-shared")).toHaveTextContent("Shared");
    });

    it("a cancelled biometric prompt shares nothing", async () => {
      pin(PINNED_KEY);
      runtime.invoke.mockImplementation(async (command) => {
        if (command === "secret_list_names") return ["GITHUB_TOKEN"];
        throw { code: "USER_CANCELLED", message: "cancelled" };
      });
      const { onShare } = renderCard();
      const approve = await screen.findByRole("button", { name: "Approve with Face ID / Biometrics" });
      await waitFor(() => expect(approve).toBeEnabled());
      await act(async () => {
        fireEvent.click(approve);
      });
      expect(await screen.findByTestId("secret-request-error")).toHaveAttribute("data-code", "USER_CANCELLED");
      expect(onShare).not.toHaveBeenCalled();
      expect(screen.queryByTestId("secret-request-shared")).toBeNull();
    });

    it("offers an inline save when the secret is not on this device, then approves it", async () => {
      pin(PINNED_KEY);
      runtime.invoke.mockImplementation(async (command) => {
        if (command === "secret_list_names") return [];
        if (command === "secret_save") return null;
        if (command === "secret_approve_and_seal") return ENVELOPE;
        throw new Error(`unexpected command ${command}`);
      });
      const { onShare } = renderCard();
      const field = (await screen.findByLabelText("Value for GITHUB_TOKEN")) as HTMLInputElement;
      fireEvent.change(field, { target: { value: "new-value" } });
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Save and approve with Face ID / Biometrics" }));
      });
      expect(runtime.invoke).toHaveBeenCalledWith("secret_save", { name: "GITHUB_TOKEN", value: "new-value" });
      expect(field.value).toBe("");
      expect(onShare).toHaveBeenCalledWith(ENVELOPE);
    });
  });
});
