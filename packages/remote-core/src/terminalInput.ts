/**
 * Numbered terminal input (`inputAckV1`): each frame has a number, so one whose fate is unknown can
 * be sent again and is written once. These functions hold the state; the caller owns the socket, the
 * hashing and what is shown.
 */

export const INPUT_ACK_CAPABILITY = "inputAckV1";
export const MAX_UNACKED_INPUT_FRAMES = 1_024;
export const MAX_UNACKED_INPUT_BYTES = 256 * 1024;

/** Mirrors `ServerControlMessage::InputAck` in `src-tauri/src/remote/protocol.rs`. */
export type InputAckMessage = {
  readonly type: "inputAck";
  readonly clientInstanceId: string;
  readonly ptyIncarnation: string;
  readonly inputEpoch: number;
  readonly acceptedSeq: number;
  readonly committedSeq: number;
};

/** Mirrors `ServerControlMessage::InputReset`: unacknowledged input is discarded and the client
 * continues at `nextEpoch`, sequence 1. */
export type InputResetMessage = {
  readonly type: "inputReset";
  readonly ptyIncarnation: string;
  readonly nextEpoch: number;
  readonly reason: string;
};

function isWireU64(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

/** Parses an untrusted control frame as `inputAck` / `inputReset`; anything else is `null`. */
export function parseInputControlMessage(value: unknown): InputAckMessage | InputResetMessage | null {
  if (typeof value !== "object" || value === null) return null;
  const frame = value as Record<string, unknown>;
  if (
    frame.type === "inputAck"
    && typeof frame.clientInstanceId === "string"
    && typeof frame.ptyIncarnation === "string"
    && isWireU64(frame.inputEpoch)
    && isWireU64(frame.acceptedSeq)
    && isWireU64(frame.committedSeq)
  ) {
    return {
      type: "inputAck",
      clientInstanceId: frame.clientInstanceId,
      ptyIncarnation: frame.ptyIncarnation,
      inputEpoch: frame.inputEpoch,
      acceptedSeq: frame.acceptedSeq,
      committedSeq: frame.committedSeq,
    };
  }
  if (
    frame.type === "inputReset"
    && typeof frame.ptyIncarnation === "string"
    && isWireU64(frame.nextEpoch)
    && typeof frame.reason === "string"
  ) {
    return { type: "inputReset", ptyIncarnation: frame.ptyIncarnation, nextEpoch: frame.nextEpoch, reason: frame.reason };
  }
  return null;
}

/** One numbered frame the host has not committed yet; replayed byte-for-byte. */
export type UnackedInputFrame = {
  readonly inputSeq: number;
  readonly data: string;
  /** Lowercase hex SHA-256 of the UTF-8 text. Missing while it is being computed. */
  payloadSha256?: string;
  readonly byteLength: number;
};

export type SequencedInputStream = {
  readonly ptyIncarnation: string;
  readonly inputEpoch: number;
  nextSeq: number;
  acceptedSeq: number;
  committedSeq: number;
  unacked: UnackedInputFrame[];
  unackedBytes: number;
};

export function newInputStream(ptyIncarnation: string, inputEpoch: number): SequencedInputStream {
  return { ptyIncarnation, inputEpoch, nextSeq: 1, acceptedSeq: 0, committedSeq: 0, unacked: [], unackedBytes: 0 };
}

export const inputText = (frames: readonly UnackedInputFrame[]): string => frames.map((frame) => frame.data).join("");

/** Takes the next number for `data`, or null when too much is waiting for an answer already. */
export function appendInput(stream: SequencedInputStream, data: string, payloadSha256?: string): UnackedInputFrame | null {
  const byteLength = new TextEncoder().encode(data).byteLength;
  if (stream.unacked.length >= MAX_UNACKED_INPUT_FRAMES || stream.unackedBytes + byteLength > MAX_UNACKED_INPUT_BYTES) return null;
  const frame: UnackedInputFrame = { inputSeq: stream.nextSeq, data, payloadSha256, byteLength };
  stream.nextSeq += 1;
  stream.unacked.push(frame);
  stream.unackedBytes += byteLength;
  return frame;
}

/**
 * Takes back `frame` and all behind it, and their numbers, because the host takes nothing behind a
 * gap. Only for frames that were never sent.
 */
export function takeBackInput(stream: SequencedInputStream, frame: UnackedInputFrame): UnackedInputFrame[] {
  const at = stream.unacked.indexOf(frame);
  if (at < 0) return [];
  const back = stream.unacked.splice(at);
  stream.unackedBytes -= back.reduce((total, { byteLength }) => total + byteLength, 0);
  stream.nextSeq = frame.inputSeq;
  return back;
}

/** Applies an `inputAck`; true when it released frames. */
export function commitInput(stream: SequencedInputStream | null, clientInstanceId: string, ack: InputAckMessage): boolean {
  if (
    stream === null ||
    ack.clientInstanceId !== clientInstanceId ||
    ack.ptyIncarnation !== stream.ptyIncarnation ||
    ack.inputEpoch !== stream.inputEpoch
  ) return false;
  stream.acceptedSeq = Math.max(stream.acceptedSeq, ack.acceptedSeq);
  // Accepted bytes may still be lost before the PTY write; only a commit releases a frame.
  if (ack.committedSeq <= stream.committedSeq) return false;
  stream.committedSeq = ack.committedSeq;
  stream.unacked = stream.unacked.filter((frame) => frame.inputSeq > stream.committedSeq);
  stream.unackedBytes = stream.unacked.reduce((total, frame) => total + frame.byteLength, 0);
  return true;
}

/** Whether a reset leaves the fate of the waiting frames open. Every other reset wrote none of them. */
export function isWriteOutcomeUnknown({ reason }: InputResetMessage): boolean {
  // `writeOutcomeUnknown`, `write_outcome_unknown` and `WriteOutcomeUnknown` all name one reason.
  const camel = reason.replace(/[_-]([a-z])/gi, (_match, letter: string) => letter.toUpperCase());
  return camel.charAt(0).toLowerCase() + camel.slice(1) === "writeOutcomeUnknown";
}

/** The binding a `remoteStatus` frame advertises, or null on an older host. */
export function parseInputAckHandshake(frame: Record<string, unknown>): { ptyIncarnation: string; inputEpoch: number | null } | null {
  const { capabilities, ptyIncarnation, inputEpoch } = frame;
  if (!Array.isArray(capabilities) || !capabilities.includes(INPUT_ACK_CAPABILITY)) return null;
  if (typeof ptyIncarnation !== "string" || ptyIncarnation.length === 0) return null;
  const epoch = typeof inputEpoch === "number" && Number.isSafeInteger(inputEpoch) && inputEpoch >= 1 ? inputEpoch : null;
  return { ptyIncarnation, inputEpoch: epoch };
}

/**
 * Binds the stream to a new socket. An intact one keeps its frames, which are to be sent again as
 * they were. With another PTY or epoch nobody knows whether they were written: `unknown`.
 */
export function rebindInput(
  stream: SequencedInputStream | null,
  handshake: { ptyIncarnation: string; inputEpoch: number | null },
): { stream: SequencedInputStream; intact: boolean; unknown: UnackedInputFrame[] } {
  if (
    stream !== null &&
    stream.ptyIncarnation === handshake.ptyIncarnation &&
    (handshake.inputEpoch === null || handshake.inputEpoch === stream.inputEpoch)
  ) return { stream, intact: true, unknown: [] };
  const next = newInputStream(handshake.ptyIncarnation, handshake.inputEpoch ?? stream?.inputEpoch ?? 1);
  return { stream: next, intact: false, unknown: stream?.unacked ?? [] };
}

export function sequencedWriteFrame(
  generation: string | number | null,
  clientInstanceId: string,
  stream: SequencedInputStream,
  frame: UnackedInputFrame,
): string {
  return JSON.stringify({
    type: "remoteWrite",
    generation,
    data: frame.data,
    clientInstanceId,
    ptyIncarnation: stream.ptyIncarnation,
    inputEpoch: stream.inputEpoch,
    inputSeq: frame.inputSeq,
    payloadSha256: frame.payloadSha256,
  });
}
