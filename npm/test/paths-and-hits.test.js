// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Final round: the whole path to the cache is checked from its resolved root
// up to /, and a cache hit must be a file nobody else can have changed.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary } = require("../lib/core.js");
const { VERSION, TARGET, GOOD, sumsFor, serving, offline, tempRoot } = require("./helpers.js");

const skip = { skip: process.platform === "win32" && "POSIX owners and modes" };
const setup = (root, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot: root,
  ...extra,
});

test("a symlinked cache root is resolved once and every later path is built from the target", skip, async (t) => {
  const real = tempRoot(t);
  const holder = tempRoot(t);
  const link = path.join(holder, "cache-link");
  fs.symlinkSync(real, link);
  const file = await ensureBinary(setup(link, { get: serving(GOOD).get }));
  assert.ok(file.startsWith(real), `${file} is under the resolved root ${real}`);
});

test("a group-writable ancestor of the cache root is refused, and named", skip, async (t) => {
  const top = tempRoot(t);
  const middle = path.join(top, "middle");
  fs.mkdirSync(path.join(middle, "cache"), { recursive: true, mode: 0o700 });
  fs.chmodSync(middle, 0o775);
  const net = serving(GOOD);
  await assert.rejects(ensureBinary(setup(path.join(middle, "cache"), { get: net.get })), (error) => {
    assert.match(error.message, /writable/i);
    assert.ok(error.message.includes(middle), error.message);
    return true;
  });
  assert.strictEqual(net.seen.length, 0);
});

test("an ancestor owned by someone else (not root) is refused; a sticky world-writable one is fine", skip, async (t) => {
  const top = tempRoot(t);
  const middle = path.join(top, "middle");
  fs.mkdirSync(path.join(middle, "cache"), { recursive: true, mode: 0o700 });
  const mine = process.getuid();
  const ownerOf = (dir) => (dir === middle ? mine + 1 : mine);
  const net = serving(GOOD);
  await assert.rejects(ensureBinary(setup(path.join(middle, "cache"), { get: net.get, ownerOf })), /not owned/i);
  assert.strictEqual(net.seen.length, 0);
  fs.chmodSync(middle, 0o1777);
  await ensureBinary(setup(path.join(middle, "cache"), { get: serving(GOOD).get }));
});

async function cached(t) {
  const root = tempRoot(t);
  const file = await ensureBinary(setup(root, { get: serving(GOOD).get }));
  return { root, file, inode: fs.statSync(file).ino };
}

test("a cached file that group or others can write is a miss, replaced by a new file", skip, async (t) => {
  const { root, file, inode } = await cached(t);
  fs.chmodSync(file, 0o775);
  const net = serving(GOOD);
  await ensureBinary(setup(root, { get: net.get }));
  assert.strictEqual(net.seen.length, 1);
  assert.notStrictEqual(fs.statSync(file).ino, inode, "a new inode: the old one may be written by others");
  assert.strictEqual(fs.statSync(file).mode & 0o777, 0o755);
});

test("a cached file with another hard link is a miss, replaced by a new inode", skip, async (t) => {
  const { root, file, inode } = await cached(t);
  const extra = path.join(root, "extra-name");
  fs.linkSync(file, extra);
  const net = serving(GOOD);
  await ensureBinary(setup(root, { get: net.get }));
  assert.strictEqual(net.seen.length, 1);
  assert.strictEqual(fs.statSync(file).nlink, 1);
  assert.strictEqual(fs.statSync(extra).ino, inode, "the other name still holds the old inode");
});

test("a cached file owned by someone else is a miss", skip, async (t) => {
  const { root, file } = await cached(t);
  const mine = process.getuid();
  const ownerOf = (target) => (target === file ? mine + 1 : mine);
  const net = serving(GOOD);
  await ensureBinary(setup(root, { get: net.get, ownerOf }));
  assert.strictEqual(net.seen.length, 1);
});

test("a good cached binary that already can run is not chmod-ed: a read-only cache still starts", skip, async (t) => {
  const { root, file } = await cached(t);
  t.mock.method(fs, "chmodSync", () => {
    throw Object.assign(new Error("read-only file system"), { code: "EROFS" });
  });
  const quiet = offline();
  assert.strictEqual(await ensureBinary(setup(root, { get: quiet.get })), file);
  assert.strictEqual(quiet.seen.length, 0);
});
