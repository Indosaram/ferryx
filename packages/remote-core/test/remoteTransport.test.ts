import { MAX_OUTBOUND_BUFFER_BYTES, WebSocketTerminalTransport, type TerminalSocket } from "../src/remoteTransport";

function harness() {
  const requests: { url: string; authorization: unknown }[] = [];
  const urls: string[] = [];
  const sent: (string | Uint8Array)[] = [];
  let readyState = 0;
  const socket: TerminalSocket = {
    binaryType: "blob",
    get readyState() {
      return readyState;
    },
    onopen: null,
    onmessage: null,
    send: (data) => void sent.push(data),
    close() {},
  };
  const transport = new WebSocketTerminalTransport("https://gateway.example/", "secret", {
    fetch: async (url, init) => {
      requests.push({ url, authorization: (init?.headers as Record<string, string>).Authorization });
      return new Response(JSON.stringify({ ticket: "a b" }));
    },
    createSocket: (url) => {
      urls.push(url);
      return socket;
    },
  });
  const open = () => {
    readyState = 1;
    socket.onopen?.();
  };
  return { transport, socket, requests, urls, sent, open };
}

describe("remote terminal transport ports", () => {
  it("puts a single-use ticket, never the token, in the socket URL", async () => {
    const { transport, socket, requests, urls } = harness();
    await transport.attach("s1");
    expect(requests).toEqual([{ url: "https://gateway.example/api/v1/socket-ticket", authorization: "Bearer secret" }]);
    expect(urls).toEqual(["wss://gateway.example/api/v1/terminal/s1?ticket=a%20b"]);
    expect(socket.binaryType).toBe("arraybuffer");
  });

  it("queues writes in order until the socket opens and drops what exceeds the bound", async () => {
    const { transport, sent, open } = harness();
    await transport.attach("s1");
    transport.write("s1", "a");
    transport.resize("s1", 80, 24);
    transport.write("s1", new Uint8Array(MAX_OUTBOUND_BUFFER_BYTES));
    expect(sent).toEqual([]);
    expect(transport.getOutboundDropCount("s1")).toBe(1);
    open();
    expect(sent).toEqual([new TextEncoder().encode("a"), JSON.stringify({ type: "resize", cols: 80, rows: 24 })]);
    expect(transport.getOutboundBufferSize("s1")).toBe(0);
  });
});
