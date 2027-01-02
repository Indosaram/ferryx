export type TimerHandle = number;

export interface Clock {
  now(): number;
  setTimeout(callback: () => void, delayMs: number): TimerHandle;
  clearTimeout(handle: TimerHandle): void;
}

export interface RandomBytesProvider {
  getRandomBytes(length: number): Uint8Array;
}

export interface IdGenerator {
  nextId(): string;
}
