// Stands in front of the local relay, so that single answers of the account service can be replaced.
import net from "node:net";
import { readFileSync } from "node:fs";
const [port, upstream, modeFile] = process.argv.slice(2);
const mode = () => { try { return readFileSync(modeFile, "utf8").trim(); } catch { return ""; } };
const stopped = { code: "REMOTE_SUSPENDED", message: "x", plan: "free", status: "stopped", graceEndsAt: 1797000000, stoppedAt: 1797600000, details: { plan: "free", status: "stopped", graceEndsAt: 1797000000, stoppedAt: 1797600000 } };
const REPLACED = {
  fail: { "GET /api/account/v1/machines": [500, { code: "INTERNAL", message: "x" }] },
  empty: { "GET /api/account/v1/machines": [200, []] },
  slow: { "GET /api/account/v1/machines": null },
  plan: { "GET /api/account/v1/machines": [403, stopped], "GET /api/account/v1/billing/entitlement": [200, { plan: "free", status: "stopped", machineLimit: 1, machinesUsed: 3, graceEndsAt: 1797000000 }] },
};
net.createServer((client) => {
  client.on("error", () => {});
  let head = Buffer.alloc(0);
  const first = (data) => {
    head = Buffer.concat([head, data]);
    const end = head.indexOf("\r\n\r\n");
    if (end < 0) return;
    client.off("data", first);
    // Whatever comes from here on is kept until the relay is connected: a body can follow its head late.
    const waiting = [];
    let server = null;
    client.on("data", (more) => (server ? server.write(more) : waiting.push(more)));
    let text = head.subarray(0, end).toString("latin1");
    const request = text.split(" ").slice(0, 2).join(" ").split("?")[0];
    const answers = REPLACED[mode()];
    console.log(request.replace(/[0-9a-f-]{20,}/g, "<id>"), answers && request in answers ? mode() : "");
    if (answers && request in answers) {
      const answer = answers[request];
      if (!answer) return;
      const body = JSON.stringify(answer[1]);
      return client.end(`HTTP/1.1 ${answer[0]} X\r\nContent-Type: application/json\r\nContent-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`);
    }
    if (!/^upgrade:/im.test(text)) text = text.replace(/\r\nconnection:[^\r]*/i, "") + "\r\nConnection: close";
    const link = net.connect(Number(upstream), "127.0.0.1", () => {
      link.write(Buffer.concat([Buffer.from(text, "latin1"), head.subarray(end), ...waiting]));
      server = link;
    });
    link.on("data", (answer) => client.write(answer));
    link.on("end", () => client.end());
    client.on("end", () => link.end());
    client.on("close", () => link.destroy());
    link.on("error", () => client.destroy());
  };
  client.on("data", first);
}).listen(Number(port), "127.0.0.1", () => console.log("PROXY READY"));
