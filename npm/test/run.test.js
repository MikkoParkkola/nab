// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Every refusal class, driven through `run` with a spawn spy: exit 1 and not a
// single spawn. Also the escape route NAB_MCP_BIN and the per-platform cache
// root and file name.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { EventEmitter } = require("node:events");
const core = require("../lib/core.js");
const { VERSION, URL, TARGET, GOOD, sumsFor, fakeNet, serving, offline, tempRoot, until } = require("./helpers.js");

const ASSET_HOST = "https://release-assets.githubusercontent.com/a/b?sig=1";
const posix = process.platform !== "win32";

// One run of the launcher with everything injected; returns what it did.
async function runWith(t, overrides = {}) {
  const calls = { spawn: [], exit: [], stderr: [] };
  const options = {
    argv: ["--flag", "value"],
    env: {},
    platform: "linux",
    arch: "x64",
    version: VERSION,
    checksums: sumsFor(GOOD),
    cacheRoot: tempRoot(t),
    get: serving(GOOD).get,
    spawn: (file, args, opts) => {
      calls.spawn.push({ file, args, opts });
      const child = new EventEmitter();
      setImmediate(() => child.emit("exit", 0, null));
      return child;
    },
    exit: (code) => calls.exit.push(code),
    stderr: (text) => calls.stderr.push(text),
    proc: new EventEmitter(),
    ...overrides,
  };
  await core.run(options);
  return { calls, options };
}
const refused = (calls) => {
  assert.deepStrictEqual(calls.exit, [1]);
  assert.strictEqual(calls.spawn.length, 0, "no child was started");
};

test("a good first start spawns the cached file with inherited stdio and the arguments", async (t) => {
  const { calls, options } = await runWith(t);
  assert.strictEqual(calls.spawn.length, 1);
  assert.deepStrictEqual(calls.spawn[0].args, ["--flag", "value"]);
  assert.strictEqual(calls.spawn[0].opts.stdio, "inherit");
  assert.strictEqual(calls.spawn[0].file, core.cacheFile(options.cacheRoot, VERSION, TARGET));
  assert.deepStrictEqual(calls.exit, [0]);
});

test("a cache directory the launcher refuses starts nothing", { skip: !posix }, async (t) => {
  const root = tempRoot(t);
  fs.mkdirSync(path.join(root, "x"));
  fs.symlinkSync(path.join(root, "x"), path.join(root, "nab"));
  refused((await runWith(t, { cacheRoot: root })).calls);
});

test("a missing checksum line starts nothing and makes no request", async (t) => {
  const quiet = offline();
  const { calls } = await runWith(t, { checksums: sumsFor(GOOD, "nab-mcp-other"), get: quiet.get });
  refused(calls);
  assert.strictEqual(quiet.seen.length, 0);
});

test("a checksum mismatch starts nothing", async (t) => {
  refused((await runWith(t, { get: serving(Buffer.from("tampered")).get })).calls);
});

test("a tampered cache file whose replacement also fails starts nothing", async (t) => {
  const root = tempRoot(t);
  await runWith(t, { cacheRoot: root });
  fs.writeFileSync(core.cacheFile(root, VERSION, TARGET), "poisoned");
  refused((await runWith(t, { cacheRoot: root, get: serving(Buffer.from("also wrong")).get })).calls);
});

test("a redirect off GitHub starts nothing and the other host is never asked", async (t) => {
  const net = fakeNet({ [URL]: { status: 302, location: "https://evil.example/x" } });
  refused((await runWith(t, { get: net.get })).calls);
  assert.deepStrictEqual(net.seen, [URL]);
});

test("a body past the cap starts nothing, though its bytes match their own checksum line", async (t) => {
  const body = Buffer.alloc(12, 7); // hash-valid: the cap is the only possible refusal
  const net = fakeNet({ [URL]: { chunks: [body.subarray(0, 6), body.subarray(6)] } });
  const { calls } = await runWith(t, { get: net.get, limits: { maxBytes: 10 }, checksums: sumsFor(body) });
  refused(calls);
  assert.ok(net.answers[0].destroyed);
  assert.match(calls.stderr.join("\n"), /too large|size cap/i);
});

test("a stalled download starts nothing once the deadline passes", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const net = fakeNet({ [URL]: { chunks: [GOOD], hang: true } });
  const running = runWith(t, { get: net.get, limits: { deadlineMs: 1_000 } });
  await until(() => net.answers.length === 1, "the answer");
  t.mock.timers.tick(1_001);
  refused((await running).calls);
});

test("an HTTP error and an interrupted body start nothing", async (t) => {
  refused((await runWith(t, { get: fakeNet({ [URL]: { status: 404 } }).get })).calls);
  refused((await runWith(t, { get: fakeNet({ [URL]: { chunks: [GOOD.subarray(0, 3)], cut: true } }).get })).calls);
});

test("an unsupported host starts nothing and says where to go", async (t) => {
  const { calls } = await runWith(t, { platform: "win32", arch: "arm64" });
  refused(calls);
  const said = calls.stderr.join("\n");
  for (const text of ["brew install nab", "cargo install nab", "NAB_MCP_BIN", `releases/tag/v${VERSION}`]) {
    assert.ok(said.includes(text), text);
  }
});

test("a failed download names GitHub, the proxy variable of Node 24 and NAB_MCP_BIN", async (t) => {
  const { calls } = await runWith(t, { get: fakeNet({}).get });
  refused(calls);
  const said = calls.stderr.join("\n");
  for (const text of ["github.com", "NODE_USE_ENV_PROXY", "NAB_MCP_BIN"]) assert.ok(said.includes(text), text);
});

test("NAB_MCP_BIN is honoured before the platform is resolved, with no request and no hash", async (t) => {
  const quiet = offline();
  const bin = path.join(tempRoot(t), "nab-mcp");
  fs.writeFileSync(bin, "#!/bin/sh\n", { mode: 0o755 });
  const { calls } = await runWith(t, { env: { NAB_MCP_BIN: bin }, platform: "freebsd", arch: "x64", get: quiet.get, checksums: "" });
  assert.strictEqual(calls.spawn[0].file, bin);
  assert.strictEqual(quiet.seen.length, 0);
});

test("an empty, relative, missing, directory or non-executable NAB_MCP_BIN starts nothing", async (t) => {
  const dir = tempRoot(t);
  const plain = path.join(dir, "plain");
  fs.writeFileSync(plain, "x", { mode: 0o644 });
  const values = ["", "bin/nab-mcp", path.join(dir, "missing"), dir];
  if (posix) values.push(plain);
  for (const value of values) {
    const { calls } = await runWith(t, { env: { NAB_MCP_BIN: value } });
    refused(calls);
  }
});

test("a pre-release version is carried into the URL as it is", async (t) => {
  const pre = "1.0.0-beta.1";
  const url = URL.replace(VERSION, pre);
  const net = fakeNet({ [url]: { chunks: [GOOD] } });
  const { calls } = await runWith(t, { version: pre, get: net.get });
  assert.deepStrictEqual(net.seen, [url]);
  assert.deepStrictEqual(calls.exit, [0]);
});

test("the default cache root and file name follow the platform's own variables", () => {
  const root = (platform, env, home) => core.defaultCacheRoot({ platform, env, home });
  assert.strictEqual(root("linux", { XDG_CACHE_HOME: "/x/cache" }, "/home/u"), "/x/cache");
  assert.strictEqual(root("linux", {}, "/home/u"), path.join("/home/u", ".cache"));
  assert.strictEqual(root("darwin", {}, "/Users/u"), path.join("/Users/u", "Library", "Caches"));
  assert.strictEqual(root("win32", { LOCALAPPDATA: "C:\\L" }, "C:\\U"), "C:\\L");
  assert.ok(core.cacheFile("/c", "1.2.3", core.targetFor("win32", "x64")).endsWith("nab-mcp-x86_64-pc-windows-msvc.exe"));
});
