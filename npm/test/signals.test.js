// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Signals and exit codes with a real child process (POSIX): the launcher
// forwards SIGTERM, SIGINT and SIGHUP and exits only after the child has.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const childProcess = require("node:child_process");
const { EventEmitter } = require("node:events");
const core = require("../lib/core.js");
const { VERSION, tempRoot, until } = require("./helpers.js");

const skip = { skip: process.platform === "win32" && "POSIX signals" };

// Starts the launcher on the fixture child through NAB_MCP_BIN, in this process.
async function start(t, dir) {
  const bin = path.join(dir, "child.js");
  fs.copyFileSync(path.join(__dirname, "fixtures", "child.js"), bin);
  fs.chmodSync(bin, 0o755);
  process.env.NAB_TEST_DIR = dir;
  t.after(() => delete process.env.NAB_TEST_DIR);
  const proc = new EventEmitter();
  const exits = [];
  const finished = core.run({
    argv: ["--one", "two"],
    env: { ...process.env, NAB_MCP_BIN: bin },
    platform: process.platform,
    arch: process.arch,
    version: VERSION,
    checksums: "",
    cacheRoot: dir,
    get: () => {
      throw new Error("no network");
    },
    spawn: childProcess.spawn,
    exit: (code) => exits.push(code),
    stderr: () => {},
    proc,
  });
  await until(() => fs.existsSync(path.join(dir, "ready")), "the child to be ready");
  return { proc, exits, finished };
}

for (const [signal, code] of [["SIGTERM", 41], ["SIGINT", 42], ["SIGHUP", 43]]) {
  test(`${signal} reaches the real child, and the launcher exits with its code only after it`, skip, async (t) => {
    const dir = tempRoot(t);
    const { proc, exits, finished } = await start(t, dir);
    assert.deepStrictEqual(JSON.parse(fs.readFileSync(path.join(dir, "args"), "utf8")), ["--one", "two"]);
    proc.emit(signal);
    await finished;
    assert.strictEqual(fs.readFileSync(path.join(dir, "signal"), "utf8"), signal);
    assert.deepStrictEqual(exits, [code]);
  });
}

test("a child killed by a signal it does not handle is exit code 1", skip, async (t) => {
  const dir = tempRoot(t);
  const { exits, finished } = await start(t, dir);
  process.kill(Number(fs.readFileSync(path.join(dir, "pid"), "utf8")), "SIGKILL");
  await finished;
  assert.deepStrictEqual(exits, [1]);
});

test("a child that cannot start is exit code 1 with the reason on stderr", skip, async (t) => {
  const dir = tempRoot(t);
  const exits = [];
  const said = [];
  const missing = path.join(dir, "no-such-binary");
  // A file whose interpreter does not exist: exec fails (ENOENT) the same way on every
  // Unix and Node version. An empty file is not enough: older libuv runs it through sh (exit 0).
  fs.writeFileSync(missing, "#!/nonexistent/interpreter\n", { mode: 0o755 });
  await core.run({
    argv: [],
    env: { NAB_MCP_BIN: missing },
    platform: process.platform,
    arch: process.arch,
    version: VERSION,
    checksums: "",
    cacheRoot: dir,
    get: () => {},
    spawn: childProcess.spawn,
    exit: (code) => exits.push(code),
    stderr: (text) => said.push(text),
    proc: new EventEmitter(),
  });
  assert.deepStrictEqual(exits, [1]);
  assert.ok(said.join("").length > 0);
});
