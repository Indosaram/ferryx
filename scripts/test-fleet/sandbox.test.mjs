import { expect, test } from "bun:test";
import { envelope, launchCommand, parseEnvdStream } from "./sandbox.mjs";

const frame = (value, flags = 0) => {
  const bytes = envelope(value);
  bytes[0] = flags;
  return bytes;
};
const b64 = text => Buffer.from(text).toString("base64");

test("an envd stream yields the output and the exit status", () => {
  const stream = Buffer.concat([
    frame({ event: { start: { pid: 7 } } }),
    frame({ event: { data: { stdout: b64("star") } } }),
    frame({ event: { data: { stderr: b64("ted") } } }),
    frame({ event: { end: { exitCode: 3 } } }),
    frame({}, 2),
  ]);
  expect(parseEnvdStream(new Uint8Array(stream))).toEqual({ code: 3, out: "started" });
});

test("an envd stream that fails or stops early is not a successful command", () => {
  expect(() => parseEnvdStream(new Uint8Array(frame({ error: { code: "unavailable", message: "gone" } }, 2)))).toThrow("envd: unavailable gone");
  expect(() => parseEnvdStream(new Uint8Array(frame({ event: { start: { pid: 7 } } })))).toThrow("without an exit status");
});

test("the launch command writes the box script with its settings after the shebang", async () => {
  const value = "https://r2/x?a=1&b='$(id)'";
  const script = '#!/usr/bin/env bash\nprintf %s "$BUNDLE_URL"\n';
  const payload = launchCommand(script, { BUNDLE_URL: value }).match(/echo (\S+) \| base64 -d/)[1];
  const sent = Buffer.from(payload, "base64").toString();
  expect(sent.startsWith("#!/usr/bin/env bash\nexport BUNDLE_URL=")).toBe(true);
  const run = Bun.spawn(["bash", "-c", sent], { stdout: "pipe" });
  expect(await new Response(run.stdout).text()).toBe(value);
});
