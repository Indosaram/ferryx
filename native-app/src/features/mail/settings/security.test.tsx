import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, type AlertButton, Share } from "react-native";

import type { PickedFile } from "../../chat/composer/files";
import { pickFiles } from "../../chat/composer/picking";
import { MailError, type Wire } from "../data";
import { isOn, openSettings } from "./testing";
import { securityWords as say } from "./words/security";

jest.mock("../../chat/composer/picking", () => ({ pickFiles: jest.fn(async () => []) }));

type Answers = Parameters<typeof openSettings>[1];

const pgpKey = (id: string, more: Partial<Wire.PgpKeyInfo> = {}): Wire.PgpKeyInfo => ({
  id,
  account_id: "a",
  email: "a@example.com",
  key_type: "rsa2048",
  fingerprint: `FP-${id}`,
  is_private: true,
  is_default: true,
  expires_at: null,
  created_at: "2027-01-01T00:00:00Z",
  ...more,
});

const smimeCert = (id: string, more: Partial<Wire.SmimeIdentity> = {}): Wire.SmimeIdentity => ({
  id,
  account_id: "a",
  email: "a@example.com",
  subject: "CN=Alice",
  issuer: "CN=CA",
  serial_number: "1",
  fingerprint: `SM-${id}`,
  not_before: "2027-01-01T00:00:00Z",
  not_after: "2028-01-01T00:00:00Z",
  is_default: true,
  created_at: "2027-01-01T00:00:00Z",
  ...more,
});

const openSecurity = (answers: Answers = {}) => openSettings("MailSecurity", answers);

function pickedFile(name: string, bytes: Uint8Array): PickedFile & { discard: jest.Mock } {
  return {
    name,
    size: bytes.length,
    type: "application/octet-stream",
    bytes: async () => bytes,
    discard: jest.fn(),
  };
}

afterEach(() => {
  jest.restoreAllMocks();
  (pickFiles as jest.Mock).mockReset().mockResolvedValue([]);
});

test("a privacy switch keeps the other settings, and goes back when it was not saved", async () => {
  let stored: unknown = { block_remote_images: true, block_trackers: true, keep_me: 42 };
  let full = false;
  const app = await openSecurity({
    GetAppSetting: (key) => (key === "mail_behavior_prefs" ? JSON.stringify(stored) : null),
    SetAppSetting: (_key, value) => {
      if (full) throw new MailError("E_WRITE", "fail");
      stored = value;
      return null;
    },
  });
  await app.press("security-remote-images");
  expect(stored).toMatchObject({ block_remote_images: false, block_trackers: true, keep_me: 42 });
  full = true;
  await app.press("security-trackers");
  expect([isOn("security-remote-images"), isOn("security-trackers")]).toEqual([false, true]);
});

test("PGP keys support generate, file import with discard, export, and confirmed delete", async () => {
  let keys: Wire.PgpKeyInfo[] = [];
  const share = jest.spyOn(Share, "share").mockResolvedValue({ action: Share.sharedAction, activityType: undefined });
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const app = await openSecurity({
    ListPgpKeys: () => keys,
    GeneratePgpKey: (req) => {
      const created = pgpKey("k1", { email: req.email });
      keys = [created];
      return created;
    },
    ImportPgpKey: () => {
      const imported = pgpKey("k2", { email: "bob@example.com", is_private: false, is_default: false });
      keys = [...keys, imported];
      return imported;
    },
    ExportPgpKey: () => ({ key_data: "-----BEGIN PGP PUBLIC KEY BLOCK-----" }),
    DeletePgpKey: (id) => {
      keys = keys.filter((k) => k.id !== id);
      return null;
    },
  });

  await fireEvent.press(screen.getByTestId("security-open-pgp"));
  await app.settled();

  await app.headerMenu(say.pgp.add, say.pgp.generate);
  await fireEvent.press(screen.getByTestId("pgp-generate-submit"));
  await app.settled();
  expect(app.fake.called("GeneratePgpKey")).toEqual([[{ account_id: "a", email: "a@example.com", name: "a@example.com", key_type: "rsa2048" }]]);
  expect(screen.getByTestId("pgp-key-k1")).toBeTruthy();

  const file = pickedFile("bob.asc", new TextEncoder().encode("-----BEGIN PGP PUBLIC KEY BLOCK-----\nDATA"));
  (pickFiles as jest.Mock).mockResolvedValueOnce([file]);
  await app.headerMenu(say.pgp.add, say.pgp.import);
  await fireEvent.press(screen.getByTestId("pgp-import-file"));
  await app.settled();
  expect(file.discard).toHaveBeenCalledTimes(1);
  await fireEvent.press(screen.getByTestId("pgp-import-submit"));
  await app.settled();
  expect(app.fake.called("ImportPgpKey")).toEqual([[{ account_id: "a", key_data: "-----BEGIN PGP PUBLIC KEY BLOCK-----\nDATA" }]]);
  expect(screen.getByTestId("pgp-key-k2")).toBeTruthy();

  await app.choose("pgp-key-k1", say.pgp.exportPublic);
  expect(app.fake.called("ExportPgpKey")).toEqual([["k1", false]]);
  expect(share).toHaveBeenCalledWith({ message: "-----BEGIN PGP PUBLIC KEY BLOCK-----", title: "a@example.com" });

  await app.choose("pgp-key-k2", say.pgp.deleteAction);
  expect(app.fake.called("DeletePgpKey")).toEqual([]);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await app.settled();
  expect(app.fake.called("DeletePgpKey")).toEqual([["k2"]]);
  expect(screen.queryByTestId("pgp-key-k2")).toBeNull();
});

test("S/MIME certificates support file import with passphrase clearing, export, and confirmed delete", async () => {
  let certs: Wire.SmimeIdentity[] = [];
  const share = jest.spyOn(Share, "share").mockResolvedValue({ action: Share.sharedAction, activityType: undefined });
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const app = await openSecurity({
    ListSmimeIdentities: () => certs,
    ImportSmimeIdentity: () => {
      const added = smimeCert("c1");
      certs = [added];
      return added;
    },
    ExportSmimeCert: () => ({ cert_pem: "-----BEGIN CERTIFICATE-----" }),
    DeleteSmimeIdentity: (id) => {
      certs = certs.filter((c) => c.id !== id);
      return null;
    },
  });

  await fireEvent.press(screen.getByTestId("security-open-smime"));
  await app.settled();

  const file = pickedFile("alice.p12", new Uint8Array([1, 2, 3]));
  (pickFiles as jest.Mock).mockResolvedValueOnce([file]);
  await app.header(say.smime.import);
  await fireEvent.press(screen.getByTestId("smime-import-file"));
  await app.settled();
  await fireEvent.changeText(screen.getByTestId("smime-import-passphrase"), "secret");
  await fireEvent.press(screen.getByTestId("smime-import-submit"));
  await app.settled();

  expect(app.fake.called("ImportSmimeIdentity")).toEqual([[{ account_id: "a", p12_data: "AQID", password: "secret" }]]);
  expect(file.discard).toHaveBeenCalledTimes(1);
  expect(screen.getByTestId("smime-cert-c1")).toBeTruthy();

  await app.choose("smime-cert-c1", say.smime.exportCert);
  expect(share).toHaveBeenCalledWith({ message: "-----BEGIN CERTIFICATE-----", title: "a@example.com" });

  await app.choose("smime-cert-c1", say.smime.deleteAction);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await app.settled();
  expect(app.fake.called("DeleteSmimeIdentity")).toEqual([["c1"]]);
  expect(screen.queryByTestId("smime-cert-c1")).toBeNull();
});
