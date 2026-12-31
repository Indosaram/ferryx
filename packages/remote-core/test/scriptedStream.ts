import type { TunnelByteStream } from "../src/tunnel";

/** A byte stream whose peer is the test: `push` answers, `nextWrite` resolves with what was sent. */
export class ScriptedStream implements TunnelByteStream {
  isClosed = false;
  private readonly incoming: Uint8Array[] = [];
  private readonly outgoing: Uint8Array[] = [];
  private reader: ((bytes: Uint8Array) => void) | null = null;
  private writer: ((bytes: Uint8Array) => void) | null = null;

  async write(bytes: Uint8Array): Promise<void> {
    if (this.writer) {
      this.writer(bytes);
      this.writer = null;
    } else {
      this.outgoing.push(bytes);
    }
  }

  read(): Promise<Uint8Array> {
    const next = this.incoming.shift();
    if (next) return Promise.resolve(next);
    if (this.isClosed) return Promise.resolve(new Uint8Array(0));
    return new Promise((resolve) => {
      this.reader = resolve;
    });
  }

  close(): void {
    this.isClosed = true;
    this.reader?.(new Uint8Array(0));
    this.reader = null;
  }

  push(data: Uint8Array | string): void {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    if (this.reader) {
      this.reader(bytes);
      this.reader = null;
    } else {
      this.incoming.push(bytes);
    }
  }

  nextWrite(): Promise<Uint8Array> {
    const next = this.outgoing.shift();
    if (next) return Promise.resolve(next);
    return new Promise((resolve) => {
      this.writer = resolve;
    });
  }
}
