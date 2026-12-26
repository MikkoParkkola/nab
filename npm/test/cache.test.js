// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The binary cache: what runs is always a file whose bytes were hashed against
// the bundled checksum in this very start; nothing runnable is left on refusal.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary, cacheFile } = require("../lib/core.js");
const { VERSION, URL, TARGET, GOOD, sha, sumsFor, fakeNet, serving, offline, tempRoot, filesUnder } = require("./helpers.js");

const posix = process.platform !== "win32";
const options = (cacheRoot, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot,
  ...extra,
});
const mode = (file) => fs.statSync(file).mode & 0o777;

test("a good download is cached 0755 in 0700 directories, and the next start needs no network", async (t) => {
  const root = tempRoot(t);
  const net = serving(GOOD);
  const file = await ensureBinary(options(root, { get: net.get }));
  assert.strictEqual(file, cacheFile(root, VERSION, TARGET));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
  if (posix) {
    assert.strictEqual(mode(file), 0o755);
    assert.strictEqual(mode(path.dirname(file)), 0o700);
    assert.strictEqual(mode(path.dirname(path.dirname(file))), 0o700);
  }
  const quiet = offline();
  assert.strictEqual(await ensureBinary(options(root, { get: quiet.get })), file);
  assert.strictEqual(quiet.seen.length, 0, "a verified cache needs no request");
});

test("a mismatch, a half download and a missing checksum line leave nothing behind", async (t) => {
  const root = tempRoot(t);
  await assert.rejects(ensureBinary(options(root, { get: serving(Buffer.from("tampered")).get })), /checksum mismatch/i);
  const cut = fakeNet({ [URL]: { chunks: [GOOD.subarray(0, 5)], cut: true } });
  await assert.rejects(ensureBinary(options(root, { get: cut.get })));
  const quiet = offline();
  await assert.rejects(ensureBinary(options(root, { get: quiet.get, checksums: sumsFor(GOOD, "other") })), /no checksum/i);
  assert.strictEqual(quiet.seen.length, 0, "no checksum line means no request");
  assert.deepStrictEqual(filesUnder(root), []);
});

test("an empty cached file is replaced by one verified download", async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, "");
  const net = serving(GOOD);
  await ensureBinary(options(root, { get: net.get }));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
  assert.strictEqual(net.seen.length, 1);
});

test("a changed byte with the size, mtime and mode all restored is still caught", async (t) => {
  const root = tempRoot(t);
  const file = await ensureBinary(options(root, { get: serving(GOOD).get }));
  const before = fs.statSync(file);
  const flipped = Buffer.from(GOOD);
  flipped[3] ^= 1;
  fs.writeFileSync(file, flipped);
  fs.chmodSync(file, before.mode & 0o777);
  fs.utimesSync(file, before.atime, before.mtime);
  assert.strictEqual(fs.statSync(file).size, before.size);
  const net = serving(GOOD);
  await ensureBinary(options(root, { get: net.get }));
  assert.strictEqual(net.seen.length, 1, "exactly one re-download");
  assert.strictEqual(sha(fs.readFileSync(file)), sha(GOOD));
});

for (const [label, damage] of [
  ["a truncated file", (b) => b.subarray(0, b.length - 3)],
  ["an appended byte", (b) => Buffer.concat([b, Buffer.from("x")])],
]) {
  test(`${label} is not run: one re-download, then the file is good`, async (t) => {
    const root = tempRoot(t);
    const file = await ensureBinary(options(root, { get: serving(GOOD).get }));
    fs.writeFileSync(file, damage(GOOD));
    const net = serving(GOOD);
    await ensureBinary(options(root, { get: net.get }));
    assert.strictEqual(net.seen.length, 1);
    assert.strictEqual(sha(fs.readFileSync(file)), sha(GOOD));
  });
}

test("a cached file that stays wrong after the re-download is refused, and not touched by a start that cannot replace it", async (t) => {
  const root = tempRoot(t);
  const file = await ensureBinary(options(root, { get: serving(GOOD).get }));
  fs.writeFileSync(file, "poisoned");
  const net = serving(Buffer.from("still wrong"));
  await assert.rejects(ensureBinary(options(root, { get: net.get })), /checksum mismatch/i);
  assert.strictEqual(net.seen.length, 1, "one re-download, not a loop");
  // A miss deletes nothing (a concurrent start may be placing a good file);
  // the wrong file is never run, because every start hashes it again.
  assert.deepStrictEqual(filesUnder(root), [path.join("nab", VERSION, TARGET.asset)]);
  assert.strictEqual(fs.readFileSync(file, "utf8"), "poisoned");
});
