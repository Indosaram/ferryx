// What a person types, sent to a terminal at most once.
//
// A computer with `inputAckV1` numbers the frames, so a frame whose fate is unknown can be sent
// again and is written once. Every other computer gets a frame once and never again.

export const MAX_UNACKED_FRAMES = 1_024;
export const MAX_UNACKED_BYTES = 256 * 1024;

export interface InputPorts {
  clientInstanceId: string;
  sha256Hex(text: string): Promise<string>;
}

export interface InputHandlers {
  /** Text that was not sent. The person may send it again. */
  onHeld(text: string): void;
  /** Text that may or may not have been written. It is shown, and never sent again by itself. */
  onUnknown(text: string): void;
}

interface Frame {
  seq: number;
  data: string;
  bytes: number;
  hash?: string;
}

interface Stream {
  ptyIncarnation: string;
  inputEpoch: number;
  nextSeq: number;
  unacked: Frame[];
  bytes: number;
}

type Json = Record<string, unknown>;
type Send = (text: string) => void;
type Generation = string | number;

const isCount = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const isUnknownOutcome = (reason: string) => reason.replace(/[_-]/g, "").toLowerCase() === "writeoutcomeunknown";

export function createInput(ports: InputPorts, handlers: InputHandlers) {
  let stream: Stream | null = null;
  /** The socket in use: how to send, and what this computer calls it. */
  let bound: { send: Send; generation: Generation | null; sequenced: boolean } | null = null;
  /** Hashing is asynchronous; one at a time keeps the order of the frames. */
  let hashing: Promise<void> = Promise.resolve();

  function attempt(message: string): boolean {
    if (!bound) return false;
    try {
      bound.send(message);
      return true;
    } catch {
      // Nothing behind a failed send may overtake it.
      bound = null;
      return false;
    }
  }

  const text = (frames: readonly Frame[]) => frames.map((frame) => frame.data).join("");
  const begin = (ptyIncarnation: string, inputEpoch: number) => {
    stream = { ptyIncarnation, inputEpoch, nextSeq: 1, unacked: [], bytes: 0 };
  };

  /** Sends one frame. A socket that fails keeps it in `unacked` for the next one. */
  function write(of: Stream, frame: Frame): void {
    attempt(
      JSON.stringify({
        type: "remoteWrite",
        generation: bound?.generation,
        data: frame.data,
        clientInstanceId: ports.clientInstanceId,
        ptyIncarnation: of.ptyIncarnation,
        inputEpoch: of.inputEpoch,
        inputSeq: frame.seq,
        payloadSha256: frame.hash,
      }),
    );
  }

  function sendSequenced(of: Stream, data: string): void {
    const bytes = new TextEncoder().encode(data).byteLength;
    if (of.unacked.length >= MAX_UNACKED_FRAMES || of.bytes + bytes > MAX_UNACKED_BYTES) return handlers.onHeld(data);
    const frame: Frame = { seq: of.nextSeq, data, bytes };
    of.nextSeq += 1;
    of.unacked.push(frame);
    of.bytes += bytes;
    hashing = hashing.then(async () => {
      if (stream !== of || !of.unacked.includes(frame)) return;
      let hash: string;
      try {
        hash = await ports.sha256Hex(data);
      } catch {
        if (stream === of) takeBackFrom(of, frame);
        return;
      }
      frame.hash = hash;
      // Without a socket the frame waits in `unacked`, and the next status sends it.
      if (stream === of && of.unacked.includes(frame) && bound?.sequenced) write(of, frame);
    });
  }

  /**
   * A frame that cannot be sent would leave a hole in the numbers, and the computer takes nothing
   * behind a hole. None of these has left the phone, so the person gets them back in order.
   */
  function takeBackFrom(of: Stream, frame: Frame): void {
    const at = of.unacked.indexOf(frame);
    if (at < 0) return;
    const back = of.unacked.splice(at);
    of.bytes -= back.reduce((total, { bytes }) => total + bytes, 0);
    of.nextSeq = frame.seq;
    handlers.onHeld(text(back));
  }

  /** Reports what has no known fate: nothing will ask the computer about it any more. */
  function giveUp(): void {
    const pending = text(stream?.unacked ?? []);
    stream = null;
    if (pending) handlers.onUnknown(pending);
  }

  return {
    /** The terminal is shown and takes input through `send`. */
    bind(send: Send): void {
      bound = { send, generation: bound?.generation ?? null, sequenced: bound?.sequenced ?? false };
    },
    /** The socket ended. Nothing typed from here on reaches the next one by itself. */
    unbind(): void {
      bound = null;
    },
    giveUp,
    send(data: string, ready: boolean): void {
      if (!data) return;
      if (!ready || !bound) return handlers.onHeld(data);
      if (bound.sequenced && stream) return sendSequenced(stream, data);
      const { generation } = bound;
      if (!attempt(generation === null ? data : JSON.stringify({ type: "remoteWrite", generation, data }))) handlers.onHeld(data);
    },
    /** Takes a control message about input; false for every other message. */
    receive(message: Json, send: Send): boolean {
      switch (message.type) {
        case "remoteStatus": {
          const { generation, capabilities, ptyIncarnation, inputEpoch } = message;
          if (typeof generation !== "string" && typeof generation !== "number") return true;
          const sequenced = Array.isArray(capabilities) && capabilities.includes("inputAckV1") && typeof ptyIncarnation === "string" && ptyIncarnation !== "";
          const repeated = bound?.sequenced === true && bound.generation === generation;
          bound = { send, generation, sequenced };
          if (!sequenced) {
            giveUp();
            return true;
          }
          const epoch = isCount(inputEpoch) && inputEpoch >= 1 ? inputEpoch : null;
          if (stream && stream.ptyIncarnation === ptyIncarnation && (epoch === null || epoch === stream.inputEpoch)) {
            if (!repeated) for (const frame of stream.unacked) if (frame.hash) write(stream, frame);
            return true;
          }
          if (stream?.unacked.length) handlers.onUnknown(text(stream.unacked));
          begin(ptyIncarnation, epoch ?? stream?.inputEpoch ?? 1);
          return true;
        }
        case "inputAck": {
          if (!stream || message.clientInstanceId !== ports.clientInstanceId || message.ptyIncarnation !== stream.ptyIncarnation || message.inputEpoch !== stream.inputEpoch) return true;
          const { committedSeq } = message;
          if (!isCount(committedSeq)) return true;
          // Accepted is not enough: those bytes can still be lost before they are written.
          stream.unacked = stream.unacked.filter((frame) => frame.seq > committedSeq);
          stream.bytes = stream.unacked.reduce((total, frame) => total + frame.bytes, 0);
          return true;
        }
        case "inputReset": {
          const { ptyIncarnation, nextEpoch, reason } = message;
          if (typeof ptyIncarnation !== "string" || !isCount(nextEpoch) || typeof reason !== "string") return true;
          const pending = text(stream?.unacked ?? []);
          if (pending) (isUnknownOutcome(reason) ? handlers.onUnknown : handlers.onHeld)(pending);
          begin(ptyIncarnation, nextEpoch);
          return true;
        }
        default:
          return false;
      }
    },
  };
}
