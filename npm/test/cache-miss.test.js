// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// A miss deletes nothing; a verified hit is made runnable.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary, cacheFile } = require("../lib/core.js");
const { VERSION, TARGET, GOOD, sumsFor, serving, offline, tempRoot } = require("./helpers.js");

const skip = { skip: process.platform === "win32" && "POSIX modes" };
const setup = (root, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot: root,
  ...extra,
});

test("a wrong cached file is replaced by renaming over it, never deleted first", async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, "poisoned", { mode: 0o755 });
  const removed = [];
  const real = fs.rmSync;
  t.mock.method(fs, "rmSync", (target, ...rest) => {
    removed.push(String(target));
    return real(target, ...rest);
  });
  await ensureBinary(setup(root, { get: serving(GOOD).get }));
  assert.ok(!removed.includes(file), "a concurrent start may have just placed a good file there");
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
});

test("a good file another start placed during our failed download survives", async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  const hooks = { beforeVerify: () => fs.writeFileSync(file, GOOD, { mode: 0o755 }) };
  await assert.rejects(ensureBinary(setup(root, { get: serving(Buffer.from("bad")).get, hooks })), /mismatch/i);
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
});

test("a verified cache hit that is not executable is made 0755, not left to fail at spawn", skip, async (t) => {
  const root = tempRoot(t);
  const file = await ensureBinary(setup(root, { get: serving(GOOD).get }));
  fs.chmodSync(file, 0o600);
  const quiet = offline();
  assert.strictEqual(await ensureBinary(setup(root, { get: quiet.get })), file);
  assert.strictEqual(fs.statSync(file).mode & 0o777, 0o755);
  assert.strictEqual(quiet.seen.length, 0);
});
