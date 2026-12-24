// Throwaway probe (never merged): how does a plugin's .mcp.json start npx on Windows?
// Starts the exact command of plugin/.mcp.json four ways from node's child_process and sends
// initialize + tools/list; prints, per way, whether it started and how fast.
"use strict";
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const pluginDir = path.resolve(process.argv[2]);
const entry = JSON.parse(fs.readFileSync(path.join(pluginDir, ".mcp.json"), "utf8")).mcpServers.nab;
const args = entry.args.map((a) => a.replaceAll("${CLAUDE_PLUGIN_ROOT}", pluginDir));
console.log("configured command:", entry.command, JSON.stringify(args));

const ways = [
  { label: "1 spawn('npx') plain", command: "npx", options: {} },
  { label: "2 spawn('npx', shell:true)", command: "npx", options: { shell: true } },
  { label: "3 spawn('npx.cmd') plain", command: "npx.cmd", options: {} },
  { label: "4 spawn('npx.cmd', shell:true)", command: "npx.cmd", options: { shell: true } },
];

function attempt({ label, command, options }) {
  return new Promise((resolve) => {
    const t0 = Date.now();
    const out = [];
    let err = "";
    let spawnError = null;
    let child;
    try {
      child = spawn(command, args, { ...options, cwd: process.cwd(), stdio: ["pipe", "pipe", "pipe"] });
    } catch (e) {
      console.log(`[${label}] spawn threw: ${e.code || ""} ${e.message}`);
      return resolve();
    }
    child.on("error", (e) => { spawnError = e; if (!finished) done("could not start"); });
    let buffer = "";
    child.stdout.on("data", (d) => {
      buffer += d.toString();
      let i;
      while ((i = buffer.indexOf("\n")) >= 0) {
        out.push({ line: buffer.slice(0, i), at: (Date.now() - t0) / 1000 });
        buffer = buffer.slice(i + 1);
      }
      if (out.length === 1) {
        child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
        child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }) + "\n");
      }
    });
    child.stderr.on("data", (d) => { err += d.toString(); });
    let finished = false;
    const done = (why) => {
      if (finished) return;
      finished = true;
      const json = out.filter((o) => o.line.startsWith("{"));
      const tools = json[1] ? (JSON.parse(json[1].line).result || {}).tools : null;
      console.log(`[${label}] ${why}: first answer at ${out[0] ? out[0].at : "never"} s; stdout lines ${out.length}, non-JSON ${out.length - json.length}; tools ${tools ? tools.length : "none"}`);
      if (spawnError) console.log(`[${label}] spawn error: ${spawnError.code} ${spawnError.message}`);
      if (err.trim()) console.log(`[${label}] stderr: ${err.trim().split("\n").slice(0, 4).join(" | ").slice(0, 400)}`);
      try { child.stdin.end(); } catch (e) { /* closed */ }
      setTimeout(() => { try { child.kill(); } catch (e) { /* gone */ } resolve(); }, 3000);
    };
    child.on("exit", (code) => { if (!out.length || spawnError) done(`exited ${code}`); });
    const timer = setInterval(() => {
      if (out.length >= 2) { clearInterval(timer); done("ok"); }
      else if (Date.now() - t0 > 150000) { clearInterval(timer); done("timeout 150 s"); }
    }, 200);
    try {
      child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "win-probe", version: "0" } } }) + "\n");
    } catch (e) { /* spawn failed; the error handler reports it */ }
  });
}

(async () => {
  for (const way of ways) {
    await attempt(way);
  }
})();
