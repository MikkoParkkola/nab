"use strict";

// Platform choice, the package's shape, the pin, and what the launcher says
// and does around the child: signals, exit codes, stdout, refusals.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { EventEmitter } = require("node:events");
const launcher = require("../bin/nab-mcp.js");
const { VERSION, URL, TARGET, GOOD, sumsFor, fakeNet, serving, offline, tempRoot } = require("./helpers.js");

const manifest = require("../package.json");
const source = fs.readFileSync(path.join(__dirname, "..", "bin", "nab-mcp.js"), "utf8");

test("every supported host maps to one static or native asset", () => {
  const cases = [
    ["darwin", "arm64", "nab-mcp-aarch64-apple-darwin"],
    ["darwin", "x64", "nab-mcp-x86_64-apple-darwin"],
    ["linux", "x64", "nab-mcp-x86_64-unknown-linux-musl"],
    ["linux", "arm64", "nab-mcp-aarch64-unknown-linux-musl"],
    ["win32", "x64", "nab-mcp-x86_64-pc-windows-msvc.exe"],
  ];
  for (const [platform, arch, asset] of cases) {
    assert.strictEqual(launcher.targetFor(platform, arch).asset, asset, `${platform} ${arch}`);
  }
  assert.strictEqual(launcher.targetFor("win32", "x64").exe, true);
});

test("an unsupported host is named, not guessed", () => {
  for (const [platform, arch] of [["win32", "arm64"], ["freebsd", "x64"], ["linux", "ia32"], ["darwin", "ppc"]]) {
    assert.throws(() => launcher.targetFor(platform, arch), (error) => {
      assert.match(error.message, new RegExp(platform));
      assert.strictEqual(error.code, "UNSUPPORTED");
      return true;
    });
  }
});

// One run of the launcher with everything injected; returns what it did.
async function runWith(overrides = {}) {
  const child = new EventEmitter();
  child.killed = [];
  child.kill = (signal) => child.killed.push(signal);
  const calls = { spawn: [], exit: [], stderr: [] };
  const proc = new EventEmitter();
  const options = {
    argv: ["--flag", "value"],
    env: {},
    platform: "linux",
    arch: "x64",
    version: VERSION,
    checksums: sumsFor(GOOD),
    cacheRoot: tempRoot(),
    get: serving(GOOD).get,
    spawn: (file, args, opts) => {
      calls.spawn.push({ file, args, opts });
      setImmediate(() => child.emit("exit", 0, null));
      return child;
    },
    exit: (code) => calls.exit.push(code),
    stderr: (text) => calls.stderr.push(text),
    proc,
    ...overrides,
  };
  await launcher.run(options);
  return { calls, child, proc, options };
}

test("a first start downloads, verifies, spawns with inherited stdio and passes the arguments on", async () => {
  const { calls, options } = await runWith();
  assert.strictEqual(calls.spawn.length, 1);
  assert.deepStrictEqual(calls.spawn[0].args, ["--flag", "value"]);
  assert.strictEqual(calls.spawn[0].opts.stdio, "inherit");
  assert.strictEqual(calls.spawn[0].file, launcher.cacheFile(options.cacheRoot, VERSION, TARGET));
  assert.deepStrictEqual(calls.exit, [0]);
});

test("the version is the package's own and nothing in the environment changes it", async () => {
  assert.strictEqual(launcher.PACKAGE_VERSION, manifest.version);
  const net = fakeNet({ [URL.replace(VERSION, "1.2.3")]: { chunks: [GOOD] } });
  const { calls } = await runWith({
    version: "1.2.3",
    get: net.get,
    env: { NAB_VERSION: "6.6.6", NAB_MCP_VERSION: "6.6.6", npm_package_version: "6.6.6" },
  });
  assert.deepStrictEqual(net.seen, [URL.replace(VERSION, "1.2.3")]);
  assert.strictEqual(calls.spawn.length, 1);
});

test("a pre-release version is carried as it is", async () => {
  const pre = "1.0.0-beta.1";
  const url = URL.replace(VERSION, pre);
  const net = fakeNet({ [url]: { chunks: [GOOD] } });
  await runWith({ version: pre, get: net.get });
  assert.deepStrictEqual(net.seen, [url]);
});

test("NAB_MCP_BIN starts that file with no download and no hash", async () => {
  const net = offline();
  const { calls } = await runWith({ env: { NAB_MCP_BIN: "/opt/own/nab-mcp" }, get: net.get, checksums: "" });
  assert.strictEqual(calls.spawn[0].file, "/opt/own/nab-mcp");
});

test("a relative NAB_MCP_BIN is refused", async () => {
  const { calls } = await runWith({ env: { NAB_MCP_BIN: "bin/nab-mcp" } });
  assert.deepStrictEqual(calls.exit, [1]);
  assert.strictEqual(calls.spawn.length, 0);
});

test("an unsupported host exits 1 naming the manual install and NAB_MCP_BIN, spawning nothing", async () => {
  const { calls } = await runWith({ platform: "win32", arch: "arm64" });
  assert.deepStrictEqual(calls.exit, [1]);
  assert.strictEqual(calls.spawn.length, 0);
  const said = calls.stderr.join("\n");
  assert.match(said, /brew install nab/);
  assert.match(said, /cargo install nab/);
  assert.match(said, /NAB_MCP_BIN/);
  assert.match(said, new RegExp(`releases/tag/v${VERSION}`));
});

test("a refused download spawns nothing and exits 1", async () => {
  const { calls } = await runWith({ get: serving(Buffer.from("tampered")).get });
  assert.deepStrictEqual(calls.exit, [1]);
  assert.strictEqual(calls.spawn.length, 0);
});

test("a failed download says GitHub must be reachable directly and names the escape routes", async () => {
  const dead = fakeNet({});
  const { calls } = await runWith({ get: dead.get });
  assert.deepStrictEqual(calls.exit, [1]);
  const said = calls.stderr.join("\n");
  assert.match(said, /github\.com/i);
  assert.match(said, /NODE_USE_ENV_PROXY/);
  assert.match(said, /NAB_MCP_BIN/);
});

// A child that stays alive until the test lets it go.
function livingChild() {
  const child = new EventEmitter();
  child.killed = [];
  child.kill = (signal) => child.killed.push(signal);
  return child;
}

test("SIGTERM, SIGINT and SIGHUP reach the child, and the launcher exits only after it", async () => {
  for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) {
    const child = livingChild();
    const exits = [];
    const proc = new EventEmitter();
    const running = runWith({ proc, spawn: () => child, exit: (code) => exits.push(code) });
    await new Promise((done) => setTimeout(done, 40));
    proc.emit(signal);
    assert.deepStrictEqual(child.killed, [signal]);
    assert.deepStrictEqual(exits, [], "the launcher waits for the child");
    child.emit("exit", 7, null);
    await running;
    assert.deepStrictEqual(exits, [7]);
  }
});

test("a child killed by a signal is exit code 1", async () => {
  const { calls } = await runWith({
    spawn: () => {
      const child = livingChild();
      setImmediate(() => child.emit("exit", null, "SIGKILL"));
      return child;
    },
  });
  assert.deepStrictEqual(calls.exit, [1]);
});

test("a child that cannot start exits 1 with a message on stderr", async () => {
  const { calls } = await runWith({
    spawn: () => {
      const child = livingChild();
      setImmediate(() => child.emit("error", new Error("spawn EACCES")));
      return child;
    },
  });
  assert.deepStrictEqual(calls.exit, [1]);
  assert.match(calls.stderr.join("\n"), /EACCES/);
});

test("the launcher writes nothing to stdout: stdout is the MCP stream", async () => {
  const real = process.stdout.write;
  const written = [];
  process.stdout.write = (chunk, ...rest) => {
    written.push(String(chunk));
    return true;
  };
  try {
    await runWith();
    await runWith({ platform: "win32", arch: "arm64" });
    await runWith({ get: serving(Buffer.from("tampered")).get });
  } finally {
    process.stdout.write = real;
  }
  assert.deepStrictEqual(written, []);
});

test("the package has no scripts, dependencies, os or cpu fields, and ships exactly two files", () => {
  for (const field of ["scripts", "dependencies", "devDependencies", "optionalDependencies", "os", "cpu"]) {
    assert.ok(!(field in manifest), `${field} must not be present`);
  }
  assert.deepStrictEqual(manifest.files, ["bin/nab-mcp.js", "checksums-sha256.txt"]);
  assert.deepStrictEqual(manifest.bin, { "nab-mcp": "bin/nab-mcp.js" });
  assert.strictEqual(manifest.name, "@mikkoparkkola/nab");
  assert.match(manifest.engines.node, />=\s*18/);
});

test("the shipped file reads only the environment variables it documents", () => {
  const read = new Set([...source.matchAll(/process\.env\.([A-Z_]+)/g)].map((m) => m[1]));
  const allowed = new Set(["NAB_MCP_BIN", "XDG_CACHE_HOME", "LOCALAPPDATA", "HOME", "USERPROFILE"]);
  for (const name of read) assert.ok(allowed.has(name), `${name} is not a documented variable`);
  assert.ok(!/process\.env\[/.test(source), "no computed environment lookups");
});

test("the shipped entry point takes no transport, base URL or checksum path from argv or the environment", () => {
  assert.ok(!/process\.argv\.slice\(2\)\.(find|some|filter)/.test(source));
  assert.ok(!/--base-url|--checksums|NAB_BASE_URL|NAB_CHECKSUMS|NAB_DOWNLOAD/.test(source));
});
