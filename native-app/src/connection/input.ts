// What a person types, sent to a terminal at most once.
//
// A computer with `inputAckV1` numbers the frames, so a frame whose fate is unknown can be sent
// again and is written once. Every other computer gets a frame once and never again.

import {
  appendInput,
  commitInput,
  inputText as text,
  isWriteOutcomeUnknown,
  newInputStream,
  parseInputAckHandshake,
  parseInputControlMessage,
  rebindInput,
  sequencedWriteFrame,
  takeBackInput,
  type SequencedInputStream as Stream,
  type UnackedInputFrame as Frame,
} from "../../../packages/remote-core/src/terminalInput";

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

/** An account computer refuses a larger message. */
const MAX_BYTES = 64 * 1024;

type Json = Record<string, unknown>;
type Send = (data: Uint8Array | string) => void;
type Generation = string | number;

export function createInput(ports: InputPorts, handlers: InputHandlers) {
  let stream: Stream | null = null;
  /** The socket in use: how to send, and what this computer calls it. */
  let bound: { send: Send; generation: Generation | null; sequenced: boolean } | null = null;
  /** Hashing is asynchronous; one at a time keeps the order of the frames. */
  let hashing: Promise<void> = Promise.resolve();

  function attempt(message: Uint8Array | string): boolean {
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

  /** Sends one frame. A socket that fails keeps it in `unacked` for the next one. */
  function write(of: Stream, frame: Frame): void {
    attempt(sequencedWriteFrame(bound?.generation ?? null, ports.clientInstanceId, of, frame));
  }

  function sendSequenced(of: Stream, data: string): void {
    const frame = appendInput(of, data);
    if (!frame) return handlers.onHeld(data);
    hashing = hashing.then(async () => {
      if (stream !== of || !of.unacked.includes(frame)) return;
      let hash: string;
      try {
        hash = await ports.sha256Hex(data);
      } catch {
        if (stream === of) takeBackFrom(of, frame);
        return;
      }
      frame.payloadSha256 = hash;
      // Without a socket the frame waits in `unacked`, and the next status sends it.
      if (stream === of && of.unacked.includes(frame) && bound?.sequenced) write(of, frame);
    });
  }

  /**
   * A frame that cannot be sent would leave a hole in the numbers, and the computer takes nothing
   * behind a hole. None of these has left the phone, so the person gets them back in order.
   */
  function takeBackFrom(of: Stream, frame: Frame): void {
    const back = text(takeBackInput(of, frame));
    if (back) handlers.onHeld(back);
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
      if (generation !== null) {
        if (!attempt(JSON.stringify({ type: "remoteWrite", generation, data }))) handlers.onHeld(data);
        return;
      }
      // An account computer takes keys as bytes, and ignores text that is no control message.
      const bytes = new TextEncoder().encode(data);
      for (let from = 0; from < bytes.length; from += MAX_BYTES) {
        // A part of it that went out cannot be told from the rest, so the person decides.
        if (!attempt(bytes.subarray(from, from + MAX_BYTES))) return (from === 0 ? handlers.onHeld : handlers.onUnknown)(data);
      }
    },
    /** Takes a control message about input; false for every other message. */
    receive(message: Json, send: Send): boolean {
      switch (message.type) {
        case "remoteStatus": {
          const { generation } = message;
          if (typeof generation !== "string" && typeof generation !== "number") return true;
          const handshake = parseInputAckHandshake(message);
          const repeated = bound?.sequenced === true && bound.generation === generation;
          bound = { send, generation, sequenced: handshake !== null };
          if (!handshake) {
            giveUp();
            return true;
          }
          const next = rebindInput(stream, handshake);
          stream = next.stream;
          if (next.unknown.length) handlers.onUnknown(text(next.unknown));
          if (next.intact && !repeated) for (const frame of stream.unacked) if (frame.payloadSha256) write(stream, frame);
          return true;
        }
        case "inputAck":
        case "inputReset": {
          const control = parseInputControlMessage(message);
          if (control?.type === "inputAck") commitInput(stream, ports.clientInstanceId, control);
          if (control?.type !== "inputReset") return true;
          const pending = text(stream?.unacked ?? []);
          if (pending) (isWriteOutcomeUnknown(control) ? handlers.onUnknown : handlers.onHeld)(pending);
          stream = newInputStream(control.ptyIncarnation, control.nextEpoch);
          return true;
        }
        default:
          return false;
      }
    },
  };
}
