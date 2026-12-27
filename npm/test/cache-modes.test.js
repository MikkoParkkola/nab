// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Directory modes: a cache directory that others can write to is refused, and
// the launcher does not silently repair one it did not create.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary } = require("../lib/core.js");
const { VERSION, TARGET, GOOD, sumsFor, serving, tempRoot } = require("./helpers.js");

const skip = { skip: process.platform === "win32" && "POSIX modes" };
const setup = (root, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot: root,
  ...extra,
});
const modeOf = (dir) => fs.statSync(dir).mode & 0o7777;

for (const level of ["nab", "version"]) {
  for (const bits of [0o770, 0o707]) {
    test(`an existing ${level} directory with mode ${bits.toString(8)} is refused and left as it is`, skip, async (t) => {
      const root = tempRoot(t);
      fs.mkdirSync(path.join(root, "nab", VERSION), { recursive: true, mode: 0o700 });
      const dir = level === "nab" ? path.join(root, "nab") : path.join(root, "nab", VERSION);
      fs.chmodSync(dir, bits);
      const net = serving(GOOD);
      await assert.rejects(ensureBinary(setup(root, { get: net.get })), /writable/i);
      assert.strictEqual(net.seen.length, 0);
      assert.strictEqual(modeOf(dir), bits);
    });
  }
}

test("a group-writable cache root is refused and names NAB_MCP_BIN; a sticky one is accepted", skip, async (t) => {
  const root = tempRoot(t);
  fs.chmodSync(root, 0o775);
  const net = serving(GOOD);
  await assert.rejects(ensureBinary(setup(root, { get: net.get })), /writable[^]*NAB_MCP_BIN/i);
  assert.strictEqual(net.seen.length, 0);
  fs.chmodSync(root, 0o1777);
  const file = await ensureBinary(setup(root, { get: serving(GOOD).get }));
  assert.ok(fs.statSync(file).isFile());
});

test("a cache root owned by someone other than the user or root is refused", skip, async (t) => {
  const root = tempRoot(t);
  const net = serving(GOOD);
  const stranger = process.getuid() + 1;
  await assert.rejects(ensureBinary(setup(root, { get: net.get, ownerOf: () => stranger })), /not owned/i);
  assert.strictEqual(net.seen.length, 0);
});
