import {
  WebSocketTerminalTransport as CoreTerminalTransport,
  type TerminalSocket,
  type TerminalTransportPorts,
} from "@ferryx/remote-core/remoteTransport";

export { MAX_OUTBOUND_BUFFER_BYTES } from "@ferryx/remote-core/remoteTransport";

// Both globals are looked up per call, so that test stubs installed later still apply.
const browserPorts: TerminalTransportPorts = {
  fetch: (url, init) => fetch(url, init),
  createSocket: (url) => new WebSocket(url) as unknown as TerminalSocket,
};

export class WebSocketTerminalTransport extends CoreTerminalTransport {
  constructor(baseUrl: string, token: string) {
    super(baseUrl, token, browserPorts);
  }
}
