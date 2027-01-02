export type TimerHandle = { readonly __brand: "TimerHandle" };

export interface Clock {
  now(): number;
  setTimeout(callback: () => void, delayMs: number): TimerHandle;
  clearTimeout(handle: TimerHandle): void;
}

export interface Translator {
  tr(en: string, ko: string): string;
}

export interface Logger {
  warn(message: string, error?: unknown): void;
}

export interface Utf8Decoder {
  decode(bytes: Uint8Array): string;
}

export type Result<T, E> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: E };

export const defaultEnglishTranslator: Translator = {
  tr(en: string): string {
    return en;
  },
};

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
