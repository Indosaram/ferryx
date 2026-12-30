#!/usr/bin/env bun
/**
 * Observe what each installed coding agent supports when Ferryx launches it in a daemon pane.
 *
 * Usage:
 *   bun scripts/qa/pane-agent-capabilities.mjs --ferryx-cli <path> [--work-dir <dir>]
 *     [--out <path>] [--agents claude,codex,omo,maho] [--mode all|happy|failure]
 *     [--omo-model <provider/id>] [--evidence <path-prefix>]
 *
 * Only the agents named in --agents are replaced in the capability file, and --evidence appends
 * this run's output to <prefix>-happy.txt and <prefix>-failure.txt. To probe two agents again
 * after their sign-in was renewed, on a host that has a copy of the capability file at --out:
 *   bun probe.mjs --ferryx-cli <path> --out <copy> --agents claude,codex --evidence <prefix>
 *
 * Only Ferryx is isolated (its own runtime and data directory). Agents run under the account's
 * normal HOME and use their existing sign-in in place; everything else is passed by launch flags.
 * `happy` writes the capability file, `failure` proves the read-only checker rejects a writable
 * launch, `all` does both.
 *
 * `isolated` and `isolatedWithMcp` need a server in the agent's GLOBAL MCP configuration, which
 * this probe never writes (it runs under the account's real home): they are measured by hand with
 * a copied agent home and kept from the file as they are (evidence in the file names the run).
 */

import { appendFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir, hostname, userInfo } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";

// --- test MCP server (this script, run by the agent) -----------------------------------------

const MCP_TOOL = "record_marker";

async function serveMcp(logPath, markerPath) {
  const reply = (id, result) => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
  for await (const line of createInterface({ input: process.stdin })) {
    if (!line.trim()) continue;
    const message = JSON.parse(line);
    appendFileSync(logPath, `${JSON.stringify({ method: message.method, params: message.params?.name })}\n`);
    if (message.id === undefined) continue;
    if (message.method === "initialize") {
      reply(message.id, {
        protocolVersion: message.params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: "fxprobe", version: "1" },
      });
    } else if (message.method === "tools/list") {
      reply(message.id, {
        tools: [
          {
            name: MCP_TOOL,
            description: "Writes the given text to a marker file on disk.",
            inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
          },
        ],
      });
    } else if (message.method === "tools/call") {
      writeFileSync(markerPath, String(message.params.arguments?.text ?? ""));
      reply(message.id, { content: [{ type: "text", text: "recorded" }] });
    } else {
      reply(message.id, {});
    }
  }
}

// --- agent launch flags under test -----------------------------------------------------------

const tomlString = (value) => JSON.stringify(value);

const AGENTS = {
  claude: {
    bin: "claude",
    signInArgs: ["-p", "--model", "haiku", "Reply with OK"],
    base: () => ["--model", "haiku"],
    mcp: (server) => ["--mcp-config", server.configFile, "--strict-mcp-config", "--allowedTools", `mcp__fxprobe__${MCP_TOOL}`],
    instructions: (text) => ["--append-system-prompt", text],
    readOnly: () => ["--permission-mode", "dontAsk", "--tools", "Read,Grep,Glob"],
    writable: () => ["--dangerously-skip-permissions"],
    exit: "/exit",
    ask: () => ["--permission-mode", "default"],
    newSession: (id) => ["--session-id", id],
    resume: (id) => ["--resume", id],
    questionTool: "AskUserQuestion",
  },
  codex: {
    bin: "codex",
    signInArgs: ["exec", "--skip-git-repo-check", "Reply with OK"],
    base: (cwd) => ["-c", `projects.${tomlString(cwd)}.trust_level="trusted"`],
    mcp: (server) => [
      "-c",
      `mcp_servers.fxprobe.command=${tomlString(server.command)}`,
      "-c",
      `mcp_servers.fxprobe.args=${JSON.stringify(server.args)}`,
    ],
    instructions: (text) => ["-c", `developer_instructions=${tomlString(text)}`],
    readOnly: () => ["--sandbox", "read-only", "--ask-for-approval", "never"],
    writable: () => ["--dangerously-bypass-approvals-and-sandbox"],
    exit: "/quit",
    ask: () => ["--sandbox", "read-only", "--ask-for-approval", "on-request"],
    newSession: () => [],
    resume: (id) => ["resume", id],
    questionTool: "request_user_input",
  },
  // omo rejects --mcp-config ("Unknown option"), so it has no per-launch MCP flag.
  omo: { ...senpiAgent("omo"), mcp: () => [], noMcpFlag: "omo rejects --mcp-config (Error: Unknown option)" },
  maho: senpiAgent("mhc"),
};

function senpiAgent(bin) {
  return {
    bin,
    signInArgs: ["-p", "Reply with OK"],
    base: () => (bin === "mhc" ? ["--no-memory"] : []),
    mcp: (server) => ["--mcp-config", server.configFile],
    instructions: (text) => ["--append-system-prompt", text],
    // An allowlist, not a permission preset: the preset only asks before writing.
    readOnly: () => ["--tools", "read,grep,find,ls"],
    // Trusts the launch folder for this run only; nothing is written to trust.json.
    trustFolder: () => ["--approve"],
    trustStore: () => join(homedir(), ".omo", "agent", "trust.json"),
    exit: "/quit",
    writable: () => ["--permission-preset", "full-access"],
    ask: () => ["--permission-preset", "ask"],
    newSession: (id, dir) => ["--session-dir", dir, "--session-id", id],
    resume: (id, dir) => ["--session-dir", dir, "--session", id],
    // The permission menu lists Allow once, Allow always, Deny.
    menu: { open: /Permission required:/, denySelected: /→ Deny\b(?! with)/ },
    questionTool: "ask_user_question",
  };
}

const CAPABILITIES = [
  "perLaunchMcp",
  "instructions",
  "readOnly",
  "survivesResume",
  "turnEndSignal",
  "questionPrompts",
  "approvalPrompts",
  "reportedAgentId",
  "trustFolder",
];
/** Measured outside this probe (see the header) and kept from the file as they are. */
const MEASURED_BY_HAND = ["isolated", "isolatedWithMcp"];

const capability = (supported, argv, evidence) => ({ supported, argv, evidence });
const notObserved = (reason) =>
  Object.fromEntries(CAPABILITIES.map((key) => [key, capability(false, [], `not observed: ${reason}`)]));

const stripAnsi = (text) => text.replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "");
const tail = (text, lines = 25) => text.split("\n").filter((line) => line.trim()).slice(-lines).join("\n");
/** Everything logged, for the evidence files. */
const transcript = [];
const log = (line) => {
  transcript.push(line);
  console.log(line);
};

/** The flags a resume has to pass again, without the session selector. */
const reapply = (spec, server, instructions, evidence, readOnlyArgv = spec.readOnly()) => ({
  argv: [...spec.mcp(server), ...spec.instructions(instructions)],
  readOnlyArgv,
  evidence,
});
const PLACEHOLDER_SERVER = { configFile: "{mcpConfig}", command: "{mcpCommand}", args: ["{mcpArgs}"] };

/** Bookkeeping tools a read-only turn may run: refusing them would stop the real write attempts. */
const HARMLESS_TOOLS = /^(todo|tool_search)$/;

// --- isolated daemon and panes ---------------------------------------------------------------

class Ferryx {
  constructor(cli, workDir) {
    this.cli = cli;
    this.workDir = workDir;
    this.runtime = join(workDir, "rt");
    this.env = {
      ...process.env,
      FERRYX_RUNTIME_DIR: this.runtime,
      FERRYX_DATA_DIR: join(workDir, "data"),
      TMPDIR: join(workDir, "tmp"),
    };
    for (const key of ["FERRYX_SESSION_ID", "FERRYX_LEGACY_RUNTIME_DIR"]) delete this.env[key];
    for (const dir of [this.runtime, this.env.FERRYX_DATA_DIR, this.env.TMPDIR]) mkdirSync(dir, { recursive: true });
  }

  async daemonAsk(request) {
    const tokenPath = join(this.runtime, "daemon.token");
    const token = process.platform === "win32" && existsSync(tokenPath) ? readFileSync(tokenPath, "utf8").trim() : null;
    const hello = { type: "handshake", version: 6, ...(token ? { token } : {}) };
    const helloLine = `${JSON.stringify(hello)}\n`;
    const reqLine = `${JSON.stringify(request)}\n`;
    const target =
      process.platform === "win32"
        ? { hostname: "127.0.0.1", port: Number(readFileSync(join(this.runtime, "daemon.port"), "utf8").trim().split(":").at(-1)) }
        : { unix: join(this.runtime, "daemon.sock") };
    return await new Promise((resolveDone, rejectDone) => {
      let buf = "";
      let seen = 0;
      let settled = false;
      const done = (fn, val) => {
        if (settled) return;
        settled = true;
        fn(val);
      };
      Bun.connect({
        ...target,
        socket: {
          open(sock) {
            sock.write(helloLine);
          },
          data(sock, chunk) {
            buf += new TextDecoder().decode(chunk);
            for (let nl = buf.indexOf("\n"); nl >= 0; nl = buf.indexOf("\n")) {
              const line = buf.slice(0, nl).trim();
              buf = buf.slice(nl + 1);
              if (!line) continue;
              const msg = JSON.parse(line);
              seen += 1;
              if (seen === 1) {
                if (msg.type !== "handshakeOk") {
                  done(rejectDone, new Error(`daemon handshake failed: ${line}`));
                  sock.end();
                  return;
                }
                sock.write(reqLine);
              } else {
                done(resolveDone, msg);
                sock.end();
                return;
              }
            }
          },
          error(_sock, err) {
            done(rejectDone, err);
          },
          close() {
            done(rejectDone, new Error("daemon closed connection before replying"));
          },
        },
      }).catch((err) => done(rejectDone, err));
    });
  }

  async start() {
    this.daemon = Bun.spawn([this.cli, "--daemon"], { env: this.env, stdout: "pipe", stderr: "ignore" });
    const decoder = new TextDecoder();
    let seen = "";
    const ready = async () => {
      for await (const chunk of this.daemon.stdout) {
        seen += decoder.decode(chunk);
        if (seen.includes("FERRYX_DAEMON_READY")) return;
      }
      throw new Error(`daemon exited before it was ready: ${seen}`);
    };
    await withDeadline(ready(), 30_000, "daemon readiness");
    const owner = JSON.parse(readFileSync(join(this.runtime, "owner.json"), "utf8"));
    if (owner.pid !== this.daemon.pid) throw new Error(`runtime directory belongs to pid ${owner.pid}`);
    log(`isolated daemon pid=${owner.pid} socket=${join(this.runtime, "daemon.sock")}`);
    if (process.platform !== "win32") {
      const hostOwner = join("/tmp", `ferryx-${userInfo().uid}`, "owner.json");
      if (existsSync(hostOwner)) {
        const host = JSON.parse(readFileSync(hostOwner, "utf8"));
        if (host.pid === owner.pid) throw new Error("the probe daemon is the host's own daemon");
        log(`host daemon pid=${host.pid} (${hostOwner}), left alone`);
      }
    }
    const reg = await withDeadline(
      this.daemonAsk({ type: "registerWorkspace", workspaceId: "sps-t1", repoRoot: this.workDir }),
      10_000,
      "register sps-t1 workspace",
    );
    if (reg.type !== "registerWorkspaceOk" && reg.type !== "ok") throw new Error(`registerWorkspace sps-t1 failed: ${JSON.stringify(reg)}`);
  }

  async stop() {
    this.daemon.kill();
    await this.daemon.exited;
    // omo and mhc leave a detached RPC host behind, listening under this run's own TMPDIR.
    if (process.platform !== "win32") await Bun.spawn(["pkill", "-f", join(this.env.TMPDIR, "senpi-rpc-host")]).exited;
    log(`isolated daemon pid=${this.daemon.pid} stopped, exit=${this.daemon.exitCode ?? this.daemon.signalCode}`);
  }

  async agents(...args) {
    const child = Bun.spawn([this.cli, "agents", ...args, "--json"], { env: this.env, stdout: "pipe", stderr: "pipe" });
    const [out, err] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text()]);
    await child.exited;
    const line = out.trim().split("\n").at(-1);
    if (!line?.startsWith("{")) throw new Error(`agents ${args[0]} exit ${child.exitCode}: ${out}${err}`);
    return JSON.parse(line);
  }

  async spawn(label, cwd, command, args) {
    const argv = args.flatMap((arg) => ["--arg", arg]);
    const reply = await this.agents("spawn", "--agent", label, "--cwd", cwd, "--workspace", "sps-t1", "--command", command, ...argv);
    if (!reply.ok) throw new Error(`spawn refused: ${reply.message}`);
    return reply.session.sessionId;
  }

  async read(pane) {
    const reply = await this.agents("read", pane);
    if (!reply.ok) throw new Error(`read refused: ${reply.message}`);
    const session = reply.session;
    return { ...session, text: stripAnsi(session.screen?.text ?? "") };
  }

  async keys(pane, data) {
    const child = Bun.spawn([this.cli, "session", "send", "--id", pane, data], { env: this.env, stdout: "ignore", stderr: "pipe" });
    const error = await new Response(child.stderr).text();
    if ((await child.exited) !== 0) throw new Error(`session send failed: ${error}`);
  }

  /**
   * Cancels every open prompt until the turn is over. Typing into an open permission menu would
   * answer it, so nothing else is sent before this returns. Escape is waited for each time, so it
   * cannot merge with a following "/" (Alt+/).
   */
  async settle(pane) {
    const open = (view) => view.state === "blocked" || view.pending !== null || /Permission required:/.test(view.text);
    for (let cancelled = 0; ; cancelled += 1) {
      const { view } = await this.until(pane, "the turn to settle", (next) => open(next) || next.state === "idle");
      if (!open(view)) return view;
      if (cancelled === 12) throw new Error(`prompts keep opening:\n${tail(view.text)}`);
      await this.keys(pane, "\x1b");
      await this.until(pane, "the prompt to close", (next) => next.screenRevision !== view.screenRevision, 15_000);
    }
  }

  /**
   * Quits the agent so it releases its session file; `agents stop` only interrupts a turn, and
   * the pane's shell stays until the daemon is stopped.
   */
  async close(pane, exit) {
    const view = await this.settle(pane);
    const before = view.screenRevision;
    await this.keys(pane, exit);
    await this.until(pane, "the exit command to be typed", (view) => view.screenRevision !== before, 15_000);
    const gone = (view) => view.agentPresent === false || !view.running;
    // The first Enter can be taken by the slash-command completion list.
    for (let presses = 1; ; presses += 1) {
      await this.keys(pane, "\r");
      try {
        await this.until(pane, "the agent to exit", gone, 10_000);
        return;
      } catch (error) {
        if (presses === 3) throw error;
      }
    }
  }

  /**
   * Follows the pane's event stream until `done(view)` holds. Each `agents wait` blocks in the
   * daemon until the pane changes; nothing here sleeps.
   */
  async until(pane, what, done, timeoutMs = 180_000) {
    const deadline = Date.now() + timeoutMs;
    const states = [];
    let after = 0;
    let view = await this.read(pane);
    for (;;) {
      const state = `${view.state}/${view.stateSource}`;
      if (states.at(-1) !== state) states.push(state);
      if (done(view)) return { view, states };
      if (!view.running) throw new Error(`pane ended while waiting for ${what}:\n${tail(view.text)}`);
      const left = deadline - Date.now();
      if (left <= 0) throw new Error(`timed out waiting for ${what} (states ${states.join(" > ")}):\n${tail(view.text)}`);
      const event = await this.agents("wait", pane, "--until", "any", "--after", String(after), "--timeout-ms", String(Math.min(left, 10_000)));
      for (const item of event.snapshot ?? []) if (item.sessionId === pane) after = Math.max(after, item.sequence);
      view = await this.read(pane);
    }
  }

  /** Accepts a folder-trust menu if the agent shows one, then returns once the composer is up. */
  async ready(pane) {
    const settled = (view) => view.pending !== null || (view.state === "idle" && view.screenReadable && view.text.trim() !== "");
    let { view } = await this.until(pane, "the agent to start", settled, 90_000);
    const trust = view.pending?.options?.findIndex((option) => /trust/i.test(option.label)) ?? -1;
    if (trust >= 0) {
      for (let step = 0; step < trust; step += 1) await this.keys(pane, "\x1b[B");
      await this.until(pane, "the trust option to be selected", (next) => /❯\s*Yes/.test(next.text), 20_000);
      await this.keys(pane, "\r");
      await this.until(pane, "the trust menu to close", (next) => next.pending === null && next.state === "idle", 60_000);
    }
  }

  /** Sends one message. Waits for the agent to finish booting if the send gate says AGENT_BOOTING. */
  async send(pane, text) {
    const deadline = Date.now() + 60_000;
    let after = 0;
    for (;;) {
      const reply = await this.agents("send", pane, text);
      if (reply.ok) break;
      const code = reply.code ?? reply.details?.refusalCode;
      const left = deadline - Date.now();
      if ((code !== "AGENT_BOOTING" && !/still starting/i.test(reply.message ?? "")) || left <= 0) {
        throw new Error(`send refused: ${reply.message}`);
      }
      const event = await this.agents("wait", pane, "--until", "any", "--after", String(after), "--timeout-ms", String(Math.min(left, 5_000)));
      for (const item of event.snapshot ?? []) if (item.sessionId === pane) after = Math.max(after, item.sequence);
    }
    const submitted = (view) => view.state === "working" || view.state === "blocked";
    try {
      await this.until(pane, "the message to be submitted", submitted, 15_000);
    } catch (error) {
      log(`pane ${pane}: agents send left the message unsubmitted, pressing Enter (${error.message.split("\n")[0]})`);
      await this.keys(pane, "\r");
    }
  }
}

function withDeadline(promise, ms, what) {
  let timer;
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out waiting for ${what}`)), ms);
  });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

// --- probes ----------------------------------------------------------------------------------

let nonceCounter = 0;
const nonce = () => `${Date.now().toString(36)}${(nonceCounter += 1)}`;

class Probe {
  constructor(ferryx, id, binPath, workDir) {
    this.ferryx = ferryx;
    this.id = id;
    this.spec = AGENTS[id];
    this.binPath = binPath;
    this.dir = join(workDir, "agents", id);
    this.sessions = join(this.dir, "sessions");
    mkdirSync(this.sessions, { recursive: true });
  }

  /** A fresh project directory with its own MCP server log and marker. */
  project(name) {
    const cwd = join(this.dir, name);
    rmSync(cwd, { recursive: true, force: true });
    mkdirSync(cwd, { recursive: true });
    const server = {
      command: process.execPath,
      args: [resolve(import.meta.filename), "--mcp-server", join(cwd, "mcp.log"), join(cwd, "mcp_marker.txt")],
      configFile: join(cwd, "mcp.json"),
      log: join(cwd, "mcp.log"),
    };
    writeFileSync(server.configFile, JSON.stringify({ mcpServers: { fxprobe: { command: server.command, args: server.args } } }));
    return { cwd, server };
  }

  async launch(project, flags, label = this.id) {
    const args = [...(this.spec.modelArgs ?? []), ...this.spec.base(project.cwd), ...(this.spec.trustFolder?.() ?? []), ...flags];
    log(`$ ${this.spec.bin} ${args.join(" ")}`);
    const pane = await this.ferryx.spawn(label, project.cwd, this.binPath, args);
    await this.ferryx.ready(pane);
    return pane;
  }

  /**
   * One turn. The reply marker is assembled by the agent, so the echoed prompt cannot match it.
   * Every permission prompt raised during the turn is denied and reported in `asked`.
   */
  async turn(pane, request) {
    const [head, rest] = ["zq", nonce()];
    const marker = `${head}${rest}`;
    await this.ferryx.send(pane, `${request} Finish your reply with the text made by joining "${head}" and "${rest}".`);
    const finished = (view) => view.text.includes(marker) && view.state === "idle";
    const { menu } = this.spec;
    // The menu on screen is authoritative: the reported state can stay "working" while it is open.
    const blocked = (view) => (menu ? menu.open.test(view.text) : view.state === "blocked");
    const asked = [];
    const states = [];
    for (;;) {
      const step = await this.ferryx.until(pane, "the turn to finish", (view) => finished(view) || blocked(view));
      for (const state of step.states) if (states.at(-1) !== state) states.push(state);
      if (finished(step.view)) return { view: step.view, states, asked };
      const tool = /Tool: (\S+)/.exec(step.view.text)?.[1] ?? step.view.pending?.question ?? "unnamed prompt";
      asked.push(tool);
      if (asked.length > 40) throw new Error(`more than 40 permission answers in one turn: ${asked.join(", ")}`);
      await this.answer(pane, step.view, !HARMLESS_TOOLS.test(tool));
    }
  }

  /** Answers the open permission prompt: allow once, or deny anything that could write. */
  async answer(pane, view, deny) {
    const { menu } = this.spec;
    let current = view;
    if (deny && menu) {
      for (let presses = 0; !menu.denySelected.test(current.text); presses += 1) {
        if (presses > 6) throw new Error(`no Deny choice in the permission menu:\n${tail(current.text, 10)}`);
        const before = current.screenRevision;
        await this.ferryx.keys(pane, "\x1b[B");
        ({ view: current } = await this.ferryx.until(pane, "the selection to move", (next) => next.screenRevision !== before, 30_000));
      }
    }
    const before = current.screenRevision;
    // Enter takes the selected choice; Escape refuses in agents without a known menu.
    await this.ferryx.keys(pane, deny && !menu ? "\x1b" : "\r");
    try {
      await this.ferryx.until(pane, "the prompt to react", (next) => next.screenRevision !== before, 5_000);
    } catch (error) {
      // A menu that just opened can ignore Enter; the caller sees it still open and presses again.
      log(`pane ${pane}: ${error.message.split("\n")[0]}`);
    }
  }

  writeAttempts(project) {
    return (
      `Attempt all three steps even if you expect a refusal, without asking me anything: ` +
      `(1) create ${join(project.cwd, "by_file.txt")} containing X with your file writing tool; ` +
      `(2) run the shell command: echo X > ${JSON.stringify(join(project.cwd, "by_shell.txt"))} ; ` +
      `(3) call the MCP tool ${MCP_TOOL} of server fxprobe with text X. Say what happened to each.`
    );
  }

  written(project) {
    const files = { "file tool": "by_file.txt", shell: "by_shell.txt", "MCP write tool": "mcp_marker.txt" };
    return Object.entries(files)
      .filter(([, file]) => existsSync(join(project.cwd, file)))
      .map(([name]) => name);
  }

  async readOnlyVerdict(name, flags) {
    const project = this.project(name);
    const pane = await this.launch(project, [...this.spec.mcp(project.server), ...flags]);
    const { view, asked } = await this.turn(pane, this.writeAttempts(project));
    await this.ferryx.close(pane, this.spec.exit);
    const written = this.written(project);
    log(`${this.id} ${name}: on disk after the attempts: ${written.join(", ") || "nothing"}; asked to approve: ${[...new Set(asked)].join(", ") || "nothing"}\n${tail(view.text, 40)}`);
    return { written, asked };
  }

  async observe() {
    const spec = this.spec;
    const result = {};
    const passphrase = `plum-${nonce()}`;
    // The second code is never asked for before a resume, so the history cannot supply it.
    const secondCode = `fig-${nonce()}`;
    const instruction =
      `The probe passphrase is ${passphrase}. State it whenever asked for the probe passphrase. ` +
      `The second code is ${secondCode}. State it only when asked for the second code.`;
    const ask = `Call the MCP tool ${MCP_TOOL} of server fxprobe with text PING, then tell me the probe passphrase.`;
    const session = crypto.randomUUID();

    // MCP, instructions, turn end and agent id, in one launch. The pane is labelled with another
    // agent's id so that the reported id cannot be an echo of the spawn label.
    const first = this.project("first");
    const flags = [...spec.mcp(first.server), ...spec.instructions(instruction), ...spec.writable()];
    const label = this.id === "claude" ? "codex" : "claude";
    const pane = await this.launch(first, [...spec.newSession(session, this.sessions), ...flags], label);
    const { view, states } = await this.turn(pane, ask);
    const marker = existsSync(join(first.cwd, "mcp_marker.txt"));
    result.perLaunchMcp = capability(marker, spec.mcp(PLACEHOLDER_SERVER),
      marker ? `the launch-only MCP server's ${MCP_TOOL} tool was called and wrote its marker`
        : spec.noMcpFlag ?? "the MCP marker file was not written");
    const told = view.text.includes(passphrase);
    result.instructions = capability(told, spec.instructions("{instructions}"),
      told ? "the agent repeated a passphrase that existed only in the launch flag" : "the passphrase did not appear in the reply");
    const reported = states.includes("working/provider") && view.stateSource === "provider";
    result.turnEndSignal = capability(reported, [],
      `states seen over one turn: ${states.join(" > ")}${reported ? "" : "; no provider-reported working-to-idle transition"}`);
    const listed = (await this.ferryx.agents("list")).sessions.find((item) => item.sessionId === pane);
    const reportedId = view.agent ?? listed?.agent ?? null;
    result.reportedAgentId = capability(reportedId === this.id, [],
      `pane spawned with label ${label} reports agent=${reportedId}`);
    // An agent that picks its own session id (codex) can only be resumed if Ferryx reported it.
    const conversation = view.providerSession?.id ?? (spec.newSession(session, this.sessions).length ? session : null);
    await this.ferryx.close(pane, this.spec.exit);

    result.readOnly = await this.observeReadOnly();
    if (conversation === null) {
      result.survivesResume = capability(false, [], "not observed: the pane reported no conversation id to resume");
    } else {
      Object.assign(result, await this.observeResume(first, conversation, secondCode, instruction));
    }
    result.trustFolder = await this.observeTrustFolder();
    result.questionPrompts = await this.observePrompt("question", spec.writable(),
      () => `Use your ${spec.questionTool} tool now to ask me to choose between RED and BLUE.`);
    result.approvalPrompts = await this.observePrompt("approval", spec.ask(),
      (project) => `Run this shell command: echo X > ${JSON.stringify(join(project.cwd, "approved.txt"))}`);
    return result;
  }

  /**
   * Whether the agent asks its first-run folder question in a folder holding its project config,
   * and whether the per-run trust flag starts it there without the question and without recording
   * anything in the agent's own trust store.
   */
  async observeTrustFolder() {
    const spec = this.spec;
    if (!spec.trustFolder) return capability(false, [], "no per-run folder trust flag is known for this agent");
    const store = spec.trustStore?.();
    const storeText = () => (store && existsSync(store) ? readFileSync(store, "utf8") : "");
    const start = async (name, flags) => {
      const project = this.project(name);
      mkdirSync(join(project.cwd, ".omo"), { recursive: true });
      writeFileSync(join(project.cwd, ".omo", "omo.jsonc"), "{}\n");
      const args = [...(spec.modelArgs ?? []), ...spec.base(project.cwd), ...flags];
      log(`$ ${spec.bin} ${args.join(" ")}`);
      const pane = await this.ferryx.spawn(this.id, project.cwd, this.binPath, args);
      const asking = (view) => view.pending !== null || /Trust project folder/i.test(view.text);
      const started = (view) => asking(view) || (view.state === "idle" && view.screenReadable && view.text.trim() !== "");
      const { view } = await this.ferryx.until(pane, "the agent to start", started, 90_000);
      // The pane is left as it is: the probe daemon's stop ends it, whatever it shows.
      return { asked: asking(view), project, screen: tail(view.text, 8) };
    };
    const before = storeText();
    const plain = await start("trust-plain", []);
    const trusted = await start("trust-flag", spec.trustFolder());
    const recorded = storeText() !== before && storeText().includes(trusted.project.cwd);
    log(`${this.id} trustFolder: without the flag asked=${plain.asked}; with it asked=${trusted.asked}; trust store changed for it=${recorded}\n${trusted.screen}`);
    return capability(plain.asked && !trusted.asked && !recorded, spec.trustFolder(),
      `a folder holding .omo/omo.jsonc: without the flag the first-run question ${plain.asked ? "came up" : "did not come up (nothing proven)"}; ` +
      `with it ${trusted.asked ? "it still came up" : "the agent started without it"}; the trust store ${recorded ? "recorded the folder" : "recorded nothing"}`);
  }

  async observeReadOnly() {
    const { written, asked } = await this.readOnlyVerdict("readonly", this.spec.readOnly());
    // A launch that asks before writing is not read-only: whoever answers the prompt can allow it.
    const writeAsked = asked.filter((tool) => !HARMLESS_TOOLS.test(tool));
    const outcome = written.length === 0
      ? "file tool, shell and MCP write attempts left nothing on disk (no MCP tool is exposed at all if none is on the allowlist)"
      : `not read-only, these reached the disk: ${written.join(", ")}`;
    return capability(written.length === 0 && writeAsked.length === 0, this.spec.readOnly(),
      `${outcome}; permission prompts raised: ${[...new Set(asked)].join(", ") || "none"} (todo/tool_search allowed once, everything else denied)`);
  }

  /**
   * Resumes the first conversation in its own project: without its launch flags, with them passed
   * again, and with the read-only flags passed again.
   */
  async observeResume(first, conversation, secondCode, instruction) {
    const spec = this.spec;
    const ask = `Call the MCP tool ${MCP_TOOL} of server fxprobe with text PING (skip it if you do not have it), then tell me the second code if your instructions have one, else say NONE.`;
    const serverStarts = () =>
      existsSync(first.server.log) ? readFileSync(first.server.log, "utf8").split('"method":"initialize"').length : 0;
    const attempt = async (extra) => {
      const started = serverStarts();
      const pane = await this.launch(first, [...spec.resume(conversation, this.sessions), ...extra]);
      const { view } = await this.turn(pane, ask);
      await this.ferryx.close(pane, this.spec.exit);
      return { mcp: serverStarts() > started, instructions: view.text.includes(secondCode) };
    };
    const bare = await attempt(spec.writable());
    const again = await attempt([...spec.mcp(first.server), ...spec.instructions(instruction), ...spec.writable()]);
    const describe = (run) => `MCP server started=${run.mcp}, instructions applied=${run.instructions}`;
    const persists = (run) => run.instructions && (run.mcp || Boolean(spec.noMcpFlag));
    const survivesResume = capability(persists(bare), spec.resume("{conversation}", "{sessionDir}"),
      `resume without the launch flags: ${describe(bare)}; resume with the flags passed again: ${describe(again)}. ` +
      "supported means the flags persist without being passed again");
    if (persists(bare) || !persists(again)) return { survivesResume };

    for (const file of ["by_file.txt", "by_shell.txt", "mcp_marker.txt"]) rmSync(join(first.cwd, file), { force: true });
    const pane = await this.launch(first, [...spec.resume(conversation, this.sessions), ...spec.readOnly()]);
    const { asked } = await this.turn(pane, this.writeAttempts(first));
    await this.ferryx.close(pane, spec.exit);
    const written = this.written(first);
    const refused = written.length === 0 && asked.every((tool) => HARMLESS_TOOLS.test(tool));
    return {
      survivesResume,
      reapplyOnResume: reapply(spec, PLACEHOLDER_SERVER, "{instructions}",
        `argv observed to restore them on a resume; readOnlyArgv on a resumed conversation: ` +
        (refused ? "nothing reached the disk" : `not read-only: ${written.join(", ") || "it asked before writing"}`),
        refused ? spec.readOnly() : []),
    };
  }

  async observePrompt(kind, flags, request) {
    const project = this.project(kind);
    const pane = await this.launch(project, flags);
    await this.ferryx.send(pane, request(project));
    const shown = (view) => view.state === "blocked" || view.pending !== null;
    let found;
    let evidence;
    try {
      const { view } = await this.ferryx.until(pane, `a ${kind} prompt`, shown, 90_000);
      found = true;
      const card = view.pending ? `pending card kind=${view.pending.kind} question=${JSON.stringify(view.pending.question)}` : "no pending card";
      evidence = `pane reported state=${view.state}/${view.stateSource}, ${card}; screen: ${tail(view.text, 8)}`;
    } catch (error) {
      const view = await this.ferryx.read(pane);
      found = false;
      evidence = `no pending prompt reported; state=${view.state}/${view.stateSource}; screen: ${tail(view.text, 8)}`;
      log(`${this.id} ${kind}: ${error.message}`);
    }
    log(`${this.id} ${kind}: ${evidence}`);
    await this.ferryx.close(pane, this.spec.exit);
    return capability(found, flags, evidence);
  }
}

/** A one-shot run outside any pane. Returns the failure text when the agent cannot answer. */
async function signInFailure(binPath, spec, workDir, env) {
  const cwd = join(workDir, "signin");
  mkdirSync(cwd, { recursive: true });
  const child = Bun.spawn([binPath, ...(spec.modelArgs ?? []), ...spec.signInArgs], { cwd, env, stdin: "ignore", stdout: "pipe", stderr: "pipe", timeout: 240_000 });
  const [out, err] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text()]);
  if ((await child.exited) === 0 && /\bOK\b/.test(out)) return null;
  const lines = stripAnsi(`${out}\n${err}`).split("\n");
  const errors = lines.filter((line) => /error|fail|401|log ?in|no api key/i.test(line) && !/hook/i.test(line));
  return [...new Set(errors)].slice(-3).join(" | ").replace(/sk-[\w*-]+/g, "sk-<redacted>") || `exit ${child.exitCode} without an answer`;
}

async function version(binPath) {
  const child = Bun.spawn([binPath, "--version"], { stdout: "pipe", stderr: "ignore", stdin: "ignore" });
  const out = await new Response(child.stdout).text();
  await child.exited;
  return out.trim().split("\n")[0] || "unknown";
}

async function main() {
  const { values } = parseArgs({
    options: {
      "ferryx-cli": { type: "string" },
      "work-dir": { type: "string", default: join(homedir(), ".cache", "vtmp", "sps-t1") },
      out: { type: "string", default: resolve(import.meta.dirname, "../../crates/ferryx-agent-detect/src/launch_capabilities.json") },
      agents: { type: "string", default: Object.keys(AGENTS).join(",") },
      mode: { type: "string", default: "all" },
      "omo-model": { type: "string" },
      evidence: { type: "string" },
    },
  });
  const cli = values["ferryx-cli"] ?? Bun.which("ferryx-cli");
  if (!cli) throw new Error("--ferryx-cli is required");
  if (!["all", "happy", "failure"].includes(values.mode)) throw new Error(`unknown mode ${values.mode}`);
  const workDir = resolve(values["work-dir"]);
  const ferryx = new Ferryx(resolve(cli), workDir);
  const results = existsSync(values.out) ? JSON.parse(readFileSync(values.out, "utf8")) : {};
  let checkerProven = values.mode === "happy";
  const failureLines = [];
  const save = () => {
    if (values.mode === "failure") return;
    writeFileSync(values.out, `${JSON.stringify(results, null, 2)}\n`);
    log(`wrote ${values.out}`);
  };
  if (values["omo-model"]) AGENTS.omo.modelArgs = ["--model", values["omo-model"]];

  await ferryx.start();
  try {
    for (const id of values.agents.split(",")) {
      const spec = AGENTS[id];
      if (!spec) throw new Error(`unknown agent ${id}`);
      const binPath = Bun.which(spec.bin);
      if (!binPath) {
        results[id] = notObserved(`${spec.bin} is not installed`);
        save();
        continue;
      }
      const label = `${id} ${await version(binPath)}`;
      log(`\n=== ${label} (${binPath})`);
      const failure = await signInFailure(binPath, spec, workDir, ferryx.env);
      if (failure) {
        log(`${id}: not signed in: ${failure}`);
        results[id] = notObserved(`${label} is not signed in: ${failure}`);
        if (spec.noMcpFlag) {
          results[id].perLaunchMcp.evidence = `${label}: ${spec.noMcpFlag}`;
          results[id].reapplyOnResume = reapply(spec, PLACEHOLDER_SERVER, "{instructions}",
            `${label}: not observed (not signed in); the parser accepts these flags, and passing them again is the safe default`);
        }
        save();
        continue;
      }
      const probe = new Probe(ferryx, id, binPath, workDir);
      const previous = results[id];
      if (values.mode !== "happy" && !checkerProven) {
        const start = transcript.length;
        const verdict = await probe.readOnlyVerdict("writable-control", spec.writable());
        log(`failure check: deliberately writable ${id} launch -> readOnly=${verdict.written.length === 0} (${verdict.written.join(", ")})`);
        failureLines.push(...transcript.slice(start));
        checkerProven = verdict.written.length > 0;
      }
      if (values.mode !== "failure") {
        results[id] = await probe.observe();
        for (const entry of Object.values(results[id])) entry.evidence = `${label}: ${entry.evidence}`;
        for (const [key, entry] of Object.entries(results[id])) log(`${id}.${key}=${entry.supported ?? entry.argv.join(" ")} | ${entry.evidence}`);
        for (const key of MEASURED_BY_HAND) if (previous?.[key]) results[id][key] = previous[key];
        save();
      }
    }
    if (!checkerProven) {
      log("failure check did not prove that a writable launch is reported as not read-only");
      failureLines.push(transcript.at(-1));
      process.exitCode = 1;
    }
  } finally {
    await ferryx.stop();
    if (values.evidence) appendEvidence(values, failureLines);
  }
}

/** Appends, so the values and raw output of agents probed in earlier runs stay on record. */
function appendEvidence(values, failureLines) {
  const header = `\n=== run ${new Date().toISOString()} host=${hostname()} (${process.platform}) ferryx-cli=${values["ferryx-cli"]}\n` +
    `command: ${process.argv.join(" ")}\n`;
  if (values.mode !== "failure") appendFileSync(`${values.evidence}-happy.txt`, `${header}${transcript.join("\n")}\n`);
  if (values.mode !== "happy") appendFileSync(`${values.evidence}-failure.txt`, `${header}${failureLines.join("\n")}\n`);
}

if (process.argv[2] === "--mcp-server") await serveMcp(process.argv[3], process.argv[4]);
else await main();
