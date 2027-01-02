// Hands mail attachments to the phone. Everything else in this module runs without JavaScript: the
// Android bridges and workers Rust and the system call, and the iOS background refresh.
import { requireNativeModule } from "expo";

export type HandOffAction = "open" | "save" | "share";

interface NativeMail {
  /** False when the person dismissed the sheet. Rejects with an ATTACHMENT_* code. */
  handOff(path: string, name: string, action: HandOffAction): Promise<boolean>;
  /** The same for bytes that are in no file of this phone yet. */
  handOffBytes(bytes: Uint8Array, name: string, action: HandOffAction): Promise<boolean>;
  /** The phone's own sound for a new message. Silent when the phone is. */
  playNewMailSound(): void;
}

export const mailFiles = requireNativeModule<NativeMail>("FerryxMail");
