// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// What runs is what is on disk: the temp file is written in full, closed, and
// hashed from disk with bounded reads. Short writes are completed.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const { ensureBinary, cacheFile } = require("../lib/core.js");
const { VERSION, TARGET, GOOD, sha, sumsFor, serving, tempRoot, filesUnder } = require("./helpers.js");

const MIB = 1024 * 1024;
const setup = (root, bytes, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(bytes),
  cacheRoot: root,
  ...extra,
});

test("a write that takes only part of a chunk is completed, so the file equals what was received", async (t) => {
  const root = tempRoot(t);
  const real = fs.writeSync;
  t.mock.method(fs, "writeSync", (fd, buffer, ...rest) => {
    const half = Math.max(1, Math.floor(buffer.length / 2));
    return real(fd, buffer, 0, half, null) && half;
  });
  const file = await ensureBinary(setup(root, GOOD, { get: serving(GOOD).get }));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
});

test("the bytes on disk are what is verified: a file changed after writing is refused", async (t) => {
  const root = tempRoot(t);
  const hooks = {
    beforeVerify: (temp) => {
      const bytes = fs.readFileSync(temp);
      bytes[2] ^= 1;
      fs.writeFileSync(temp, bytes);
    },
  };
  await assert.rejects(ensureBinary(setup(root, GOOD, { get: serving(GOOD).get, hooks })), /checksum mismatch/i);
  assert.deepStrictEqual(filesUnder(root), []);
});

test("a cached file is hashed in bounded reads, never read whole", async (t) => {
  const root = tempRoot(t);
  const big = Buffer.alloc(3 * MIB, 5);
  const file = await ensureBinary(setup(root, big, { get: serving(big).get }));
  const reads = [];
  const wholeFile = [];
  const realRead = fs.readSync;
  const realWhole = fs.readFileSync;
  t.mock.method(fs, "readSync", (fd, buffer, ...rest) => {
    reads.push(buffer.length);
    return realRead(fd, buffer, ...rest);
  });
  t.mock.method(fs, "readFileSync", (target, ...rest) => {
    if (String(target) === file) wholeFile.push(target);
    return realWhole(target, ...rest);
  });
  assert.strictEqual(await ensureBinary(setup(root, big, { get: serving(big).get })), file);
  assert.ok(reads.length >= 3, "read in several pieces");
  assert.ok(Math.max(...reads) <= MIB, "no read buffer larger than 1 MiB");
  assert.deepStrictEqual(wholeFile, []);
  assert.strictEqual(sha(fs.readFileSync(cacheFile(root, VERSION, TARGET))), sha(big));
});

test("a cached file larger than the cap is a miss without being read", async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(`${root}/nab/${VERSION}`, { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, Buffer.alloc(2048, 1), { mode: 0o755 });
  const opened = [];
  const realOpen = fs.openSync;
  const realWhole = fs.readFileSync;
  t.mock.method(fs, "openSync", (target, ...rest) => {
    opened.push(String(target));
    return realOpen(target, ...rest);
  });
  t.mock.method(fs, "readFileSync", (target, ...rest) => {
    opened.push(String(target));
    return realWhole(target, ...rest);
  });
  const net = serving(GOOD);
  await ensureBinary(setup(root, GOOD, { get: net.get, limits: { maxBytes: 1024 } }));
  assert.ok(!opened.includes(file), "the oversized file was never opened or read");
  assert.strictEqual(net.seen.length, 1);
});
