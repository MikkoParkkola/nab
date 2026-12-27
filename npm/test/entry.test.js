// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The shipped entry point, run as users run it: `node bin/nab-mcp.js` in a copy
// of the package (stamped version, bundled checksums) with the network stubbed
// below it by a preloaded module. The shipped file has no test seam.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const childProcess = require("node:child_process");
const core = require("../lib/core.js");
const { VERSION, BASE, GOOD: SHELL_SCRIPT, sha, tempRoot, until } = require("./helpers.js");

const win = process.platform === "win32";
const noSignals = { skip: win && "POSIX signals" };
// Where there is no shell (Windows) the stand-in "nab-mcp" is a copy of node
// itself, started with a script as its first argument. NAB_TEST_NODE_BINARY=1
// uses the same route on a POSIX host, to try it without a Windows machine.
const nodeBinary = win || process.env.NAB_TEST_NODE_BINARY === "1";
const GOOD = nodeBinary ? fs.readFileSync(process.execPath) : SHELL_SCRIPT;
const program = (script) => (nodeBinary ? [path.join(__dirname, "fixtures", script)] : []);
const repo = path.join(__dirname, "..");
const asset = core.targetFor(process.platform, process.arch).asset;
const url = BASE + asset;
const cacheRoot = (home) => path.join(home, win ? "AppData/Local" : process.platform === "linux" ? ".cache" : "Library/Caches");

// A copy of the package as it would be published, with a stub network.
function fixture(t, { served = GOOD, table } = {}) {
  const dir = tempRoot(t);
  const pkg = path.join(dir, "pkg");
  for (const file of ["bin/nab-mcp.js", "lib/core.js"]) {
    fs.mkdirSync(path.dirname(path.join(pkg, file)), { recursive: true });
    fs.copyFileSync(path.join(repo, file), path.join(pkg, file));
  }
  const manifest = JSON.parse(fs.readFileSync(path.join(repo, "package.json"), "utf8"));
  fs.writeFileSync(path.join(pkg, "package.json"), JSON.stringify({ ...manifest, version: VERSION }));
  fs.writeFileSync(path.join(pkg, "checksums-sha256.txt"), `${sha(GOOD)}  ${asset}\n`);
  const body = path.join(dir, "body");
  fs.writeFileSync(body, served);
  const tablePath = path.join(dir, "net.json");
  fs.writeFileSync(tablePath, JSON.stringify(table ?? { [url]: { bodyFile: body } }));
  const home = path.join(dir, "home");
  fs.mkdirSync(home);
  const log = path.join(dir, "requests.log");
  const env = {
    PATH: process.env.PATH,
    HOME: home,
    NAB_TEST_NET: tablePath,
    NAB_TEST_NET_LOG: log,
    NAB_TEST_DIR: dir,
    NAB_TEST_OUT: path.join(dir, "out"),
    // Windows: home comes from USERPROFILE, and node itself needs SystemRoot.
    ...(win ? { USERPROFILE: home, SystemRoot: process.env.SystemRoot } : {}),
  };
  const requests = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8").split("\n").filter(Boolean) : []);
  return { dir, pkg, home, env, requests, body };
}

// The program NAB_MCP_BIN points at for the child.js tests.
function stubChild(fx) {
  if (nodeBinary) {
    const bin = path.join(fx.dir, win ? "nab-mcp.exe" : "nab-mcp");
    fs.copyFileSync(process.execPath, bin);
    return bin;
  }
  const bin = path.join(fx.dir, "child.js");
  fs.copyFileSync(path.join(__dirname, "fixtures", "child.js"), bin);
  fs.chmodSync(bin, 0o755);
  return bin;
}

function launch(fx, { args = [], env = {}, stdio, script = "out-args.js" } = {}) {
  const child = childProcess.spawn(
    process.execPath,
    ["--require", path.join(__dirname, "stub-https.js"), path.join(fx.pkg, "bin", "nab-mcp.js"), ...program(script), ...args],
    { env: { ...fx.env, ...env }, stdio: stdio ?? ["ignore", "pipe", "pipe"] },
  );
  const collected = { out: "", err: "" };
  child.stdout?.on("data", (piece) => (collected.out += piece));
  child.stderr?.on("data", (piece) => (collected.err += piece));
  const done = new Promise((resolve) => child.on("close", (code, signal) => resolve({ code, signal, ...collected })));
  return { child, done };
}

test("a good first start asks for exactly the pinned asset and starts the verified file", async (t) => {
  const fx = fixture(t);
  const { code, out } = await launch(fx, { args: ["--hello", "world"] }).done;
  assert.strictEqual(code, 0);
  assert.deepStrictEqual(fx.requests(), [url]);
  assert.strictEqual(fs.readFileSync(path.join(fx.dir, "out"), "utf8"), "--hello\nworld\n");
  assert.strictEqual(out, "", "stdout belongs to the MCP stream");
});

test("environment names and flags that look like overrides change nothing; ordinary arguments pass through", async (t) => {
  const fx = fixture(t);
  const hostile = {
    NAB_VERSION: "1.0.0",
    NAB_MCP_VERSION: "1.0.0",
    NAB_V2_URL: "http://evil.example/",
    NAB_BASE_URL: "http://evil.example/",
    NAB_CHECKSUMS: path.join(fx.dir, "evil-sums"),
    NAB_SHA256: "0".repeat(64),
    npm_package_version: "1.0.0",
    npm_config_registry: "http://evil.example/",
    HTTPS_PROXY: "http://evil.example:8080",
  };
  const args = ["--version", "1.0.0", "--base-url", "http://evil.example/", "--checksums", "x", "positional"];
  const { code } = await launch(fx, { args, env: hostile }).done;
  assert.strictEqual(code, 0);
  assert.deepStrictEqual(fx.requests(), [url], "the bundled version and URL won");
  assert.strictEqual(fs.readFileSync(path.join(fx.dir, "out"), "utf8"), `${args.join("\n")}\n`);
});

test("a refusal keeps stdout empty, says why on stderr, and never starts the child", async (t) => {
  const fx = fixture(t, { served: Buffer.from("tampered") });
  const { code, out, err } = await launch(fx).done;
  assert.strictEqual(code, 1);
  assert.strictEqual(out, "");
  assert.match(err, /checksum mismatch/i);
  assert.ok(!fs.existsSync(path.join(fx.dir, "out")), "the child never ran");
});

test("the cache root follows the host's own variables", async (t) => {
  const fx = fixture(t);
  const linux = process.platform === "linux";
  const xdg = path.join(fx.dir, "xdg");
  const env = linux ? { XDG_CACHE_HOME: xdg } : {};
  const root = linux ? xdg : cacheRoot(fx.home);
  const { code } = await launch(fx, { env }).done;
  assert.strictEqual(code, 0);
  assert.ok(fs.statSync(path.join(root, "nab", VERSION, asset)).isFile());
});

test("a second start is served from the cache with no request at all", async (t) => {
  const fx = fixture(t);
  await launch(fx).done;
  fs.rmSync(fx.env.NAB_TEST_NET_LOG);
  const { code } = await launch(fx).done;
  assert.strictEqual(code, 0);
  assert.deepStrictEqual(fx.requests(), []);
});

test("closing the child's stdin, as an MCP client does, ends the child under the shipped spawn", async (t) => {
  const fx = fixture(t);
  const bin = stubChild(fx);
  const { child, done } = launch(fx, { env: { NAB_MCP_BIN: bin }, script: "child.js", stdio: ["pipe", "pipe", "pipe"] });
  await until(() => fs.existsSync(path.join(fx.dir, "ready")), "the child to be ready");
  child.stdin.end();
  const { code } = await done;
  assert.strictEqual(code, 44, "the child saw the end of stdin and exited, and the launcher passed its code on");
  assert.strictEqual(fs.readFileSync(path.join(fx.dir, "stdin-closed"), "utf8"), "yes");
});

for (const [signal, expected] of [["SIGTERM", 41], ["SIGINT", 42]]) {
  test(`${signal} sent to the shipped launcher reaches the child, and the launcher exits with its code`, noSignals, async (t) => {
    const fx = fixture(t);
    const bin = stubChild(fx);
    const { child, done } = launch(fx, { env: { NAB_MCP_BIN: bin }, script: "child.js", stdio: ["pipe", "pipe", "pipe"] });
    await until(() => fs.existsSync(path.join(fx.dir, "ready")), "the child to be ready");
    child.kill(signal);
    const { code } = await done;
    assert.strictEqual(fs.readFileSync(path.join(fx.dir, "signal"), "utf8"), signal, "the child itself recorded it");
    assert.strictEqual(code, expected);
  });
}

test("two real processes starting on an empty cache both end with the verified binary", async (t) => {
  const fx = fixture(t);
  const table = JSON.parse(fs.readFileSync(fx.env.NAB_TEST_NET, "utf8"));
  table[url].waitForRequests = 2; // each answers only once both have asked
  fs.writeFileSync(fx.env.NAB_TEST_NET, JSON.stringify(table));
  const results = await Promise.all([launch(fx).done, launch(fx).done]);
  assert.deepStrictEqual(results.map((r) => r.code), [0, 0]);
  assert.strictEqual(fx.requests().length, 2, "both downloaded: it was a real race");
  assert.strictEqual(sha(fs.readFileSync(path.join(cacheRoot(fx.home), "nab", VERSION, asset))), sha(GOOD));
});

test("the package ships no main or exports field, only a bin", () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(repo, "package.json"), "utf8"));
  assert.ok(!("main" in manifest) && !("exports" in manifest));
  assert.deepStrictEqual(manifest.bin, { "nab-mcp": "bin/nab-mcp.js" });
});
