import Constants from "expo-constants";
import * as Crypto from "expo-crypto";

import { createStoredThemeStorage, migrate, type MigrationChoice, type MigrationNotice, PhoneData, readOldOrigin } from "../../modules/ferryx-migration";
import { strings } from "../strings";
import type { ThemeStorage } from "../ui";

/** The stored state of this phone, once it is this app's. */
export type Phone = {
  data: PhoneData;
  themes: ThemeStorage;
  /** Sentences for the first screen, about what could not be carried over. */
  notices: string[];
};
/** Why the app cannot go on yet. `noAnswer`: the start neither ended nor failed so far. */
export type StartNotice = MigrationNotice | "noAnswer";
export type Blocked = { state: "blocked"; notice: StartNotice; choices: MigrationChoice[] };
export type Started = { state: "ready"; phone: Phone } | Blocked;

/** Takes over the previous app's data, or reads what this app stored. Nothing may use the Rust core before. */
export async function startPhone(choice?: MigrationChoice): Promise<Started> {
  try {
    // Here, because loading it starts Rust.
    const { bindings } = require("../../modules/ferryx-core/src") as typeof import("../../modules/ferryx-core/src");
    const migration = await migrate(bindings, readOldOrigin, choice);
    if (migration.state === "blocked") return migration;
    const { storage, machineKeysPending, notice } = migration;
    const data = await PhoneData.open(storage, {
      deviceName: Constants.deviceName ?? "Ferryx phone",
      randomUUID: () => Crypto.randomUUID(),
      sha256Hex: (text) => Crypto.digestStringAsync(Crypto.CryptoDigestAlgorithm.SHA256, text),
      attachPublicKey: () => bindings.attachPublicKey(),
      // Opening the store gives its key to the core again.
      repairKey: async () => void (await bindings.upgradeStoreOpen()),
      clearCar: () => bindings.clearCarCredentials(),
    });
    const notices = [
      ...(notice ? [strings.migration.notices[notice]] : []),
      ...(machineKeysPending ? [strings.migration.machineKeysPending] : []),
    ];
    return { state: "ready", phone: { data, themes: createStoredThemeStorage(storage), notices } };
  } catch {
    // The text of an error can hold a path. What is left here is the id of a new phone that could not be saved.
    console.warn("The phone's stored state could not be opened");
    return { state: "blocked", notice: "storageFailed", choices: [] };
  }
}
