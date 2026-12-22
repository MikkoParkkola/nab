"use strict";

// The binary cache: what runs is always a file whose bytes were hashed against
// the bundled checksum in this very start; nothing runnable is left on refusal.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary, cacheFile } = require("../bin/nab-mcp.js");
const { VERSION, URL, ASSET, TARGET, GOOD, sha, sumsFor, fakeNet, serving, offline, tempRoot, filesUnder } = require("./helpers.js");

const posix = process.platform !== "win32";
const base = (cacheRoot, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot,
  ...extra,
});

test("a good download is cached, runnable, and used offline on the next start", async () => {
  const root = tempRoot();
  const net = serving(GOOD);
  const file = await ensureBinary(base(root, { get: net.get }));
  assert.strictEqual(file, cacheFile(root, VERSION, TARGET));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
  if (posix) assert.ok(fs.statSync(file).mode & 0o100, "owner may execute");
  const again = await ensureBinary(base(root, { get: offline().get }));
  assert.strictEqual(again, file);
});

test("a checksum mismatch is refused and nothing is left behind", async () => {
  const root = tempRoot();
  const net = serving(Buffer.from("tampered bytes"));
  await assert.rejects(ensureBinary(base(root, { get: net.get })), /checksum mismatch/i);
  assert.deepStrictEqual(filesUnder(root), []);
});

test("an asset without a checksum line is refused before any download", async () => {
  const root = tempRoot();
  const net = offline();
  await assert.rejects(
    ensureBinary(base(root, { get: net.get, checksums: sumsFor(GOOD, "nab-mcp-other") })),
    /no checksum/i,
  );
});

test("a half download leaves no file", async () => {
  const root = tempRoot();
  const net = fakeNet({ [URL]: { chunks: [GOOD.subarray(0, 5)], cut: true } });
  await assert.rejects(ensureBinary(base(root, { get: net.get })));
  assert.deepStrictEqual(filesUnder(root), []);
});

test("an empty cached file is replaced by a verified download", async () => {
  const root = tempRoot();
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, "");
  const net = serving(GOOD);
  await ensureBinary(base(root, { get: net.get }));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
  assert.strictEqual(net.seen.length, 1);
});

for (const [label, damage] of [
  ["a flipped byte", (b) => Buffer.concat([Buffer.from([b[0] ^ 1]), b.subarray(1)])],
  ["a truncated file", (b) => b.subarray(0, b.length - 3)],
  ["an appended byte", (b) => Buffer.concat([b, Buffer.from("x")])],
]) {
  test(`${label} in the cache is not run: one re-download, then the file is good`, async () => {
    const root = tempRoot();
    await ensureBinary(base(root, { get: serving(GOOD).get }));
    const file = cacheFile(root, VERSION, TARGET);
    fs.writeFileSync(file, damage(GOOD));
    const net = serving(GOOD);
    await ensureBinary(base(root, { get: net.get }));
    assert.strictEqual(net.seen.length, 1, "exactly one re-download");
    assert.strictEqual(sha(fs.readFileSync(file)), sha(GOOD));
  });
}

test("a cached file that stays wrong after the re-download is refused and removed", async () => {
  const root = tempRoot();
  await ensureBinary(base(root, { get: serving(GOOD).get }));
  const file = cacheFile(root, VERSION, TARGET);
  fs.writeFileSync(file, "poisoned");
  const net = serving(Buffer.from("still wrong"));
  await assert.rejects(ensureBinary(base(root, { get: net.get })), /checksum mismatch/i);
  assert.deepStrictEqual(filesUnder(root), []);
});

test("a symlink at the final path is replaced by a regular file, never followed", { skip: !posix }, async () => {
  const root = tempRoot();
  await ensureBinary(base(root, { get: serving(GOOD).get }));
  const file = cacheFile(root, VERSION, TARGET);
  const elsewhere = path.join(root, "elsewhere");
  fs.writeFileSync(elsewhere, GOOD);
  fs.rmSync(file);
  fs.symlinkSync(elsewhere, file);
  const net = serving(GOOD);
  await ensureBinary(base(root, { get: net.get }));
  assert.ok(fs.lstatSync(file).isFile(), "a regular file now");
  assert.strictEqual(net.seen.length, 1, "the link was not trusted even though its target is good");
});

test("the cache directories are created private (0700)", { skip: !posix }, async () => {
  const root = tempRoot();
  const file = await ensureBinary(base(root, { get: serving(GOOD).get }));
  for (const dir of [path.dirname(file), path.dirname(path.dirname(file))]) {
    assert.strictEqual(fs.statSync(dir).mode & 0o777, 0o700, dir);
  }
});

test("a symlinked version directory is refused", { skip: !posix }, async () => {
  const root = tempRoot();
  const other = path.join(root, "other");
  fs.mkdirSync(other, { mode: 0o700 });
  fs.mkdirSync(path.join(root, "nab"), { mode: 0o700 });
  fs.symlinkSync(other, path.join(root, "nab", VERSION));
  await assert.rejects(ensureBinary(base(root, { get: serving(GOOD).get })), /symlink/i);
  assert.deepStrictEqual(filesUnder(other), []);
});

test("a cache directory owned by someone else is refused", { skip: !posix }, async () => {
  const root = tempRoot();
  await ensureBinary(base(root, { get: serving(GOOD).get }));
  const stranger = process.getuid() + 1;
  await assert.rejects(ensureBinary(base(root, { get: offline().get, uid: stranger })), /not owned/i);
});

test("the temporary file is created exclusively: a planted link at its name is not followed", { skip: !posix }, async () => {
  const root = tempRoot();
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const victim = path.join(root, "victim");
  fs.writeFileSync(victim, "keep");
  fs.symlinkSync(victim, `${file}.fixed.tmp`);
  const net = serving(GOOD);
  await assert.rejects(ensureBinary(base(root, { get: net.get, tempSuffix: () => "fixed" })));
  assert.strictEqual(fs.readFileSync(victim, "utf8"), "keep");
});

test("two first starts at once both end with the verified binary", async () => {
  const root = tempRoot();
  const slow = () => fakeNet({ [URL]: { chunks: [GOOD], delay: 25 } });
  const [a, b] = await Promise.all([
    ensureBinary(base(root, { get: slow().get })),
    ensureBinary(base(root, { get: slow().get })),
  ]);
  assert.strictEqual(a, b);
  assert.strictEqual(sha(fs.readFileSync(a)), sha(GOOD));
  assert.deepStrictEqual(filesUnder(root), [path.join("nab", VERSION, ASSET)]);
});

test("a rename onto a binary another start already placed counts as success", async () => {
  const root = tempRoot();
  const file = cacheFile(root, VERSION, TARGET);
  const net = fakeNet({ [URL]: { chunks: [GOOD], delay: 20 } });
  const pending = ensureBinary(base(root, { get: net.get, renameFile: () => {
    const error = new Error("busy");
    error.code = "EBUSY";
    throw error;
  } }));
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  fs.writeFileSync(file, GOOD, { mode: 0o755 });
  assert.strictEqual(await pending, file);
  assert.deepStrictEqual(filesUnder(root), [path.join("nab", VERSION, ASSET)]);
});
