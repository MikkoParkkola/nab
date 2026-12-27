// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Cache hardening: symlinks and ownership at both directory levels (checked
// before any request), temp file modes, exclusive creation, and the races.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { ensureBinary, cacheFile } = require("../lib/core.js");
const { VERSION, URL, TARGET, GOOD, sha, sumsFor, fakeNet, serving, offline, tempRoot, filesUnder, latch, until } = require("./helpers.js");

const posix = process.platform !== "win32";
const skip = { skip: !posix && "POSIX permissions and links" };
const options = (cacheRoot, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot,
  ...extra,
});
const mode = (file) => fs.statSync(file).mode & 0o777;

test("a symlink at the final path is replaced by a regular file, never followed", skip, async (t) => {
  const root = tempRoot(t);
  const file = await ensureBinary(options(root, { get: serving(GOOD).get }));
  const elsewhere = path.join(root, "elsewhere");
  fs.writeFileSync(elsewhere, GOOD);
  fs.rmSync(file);
  fs.symlinkSync(elsewhere, file);
  const net = serving(GOOD);
  await ensureBinary(options(root, { get: net.get }));
  assert.ok(fs.lstatSync(file).isFile());
  assert.strictEqual(net.seen.length, 1, "a link is not trusted even when its target is good");
});

for (const level of ["nab", "version"]) {
  test(`a symlinked ${level} directory is refused on a clean cache, before any request`, skip, async (t) => {
    const root = tempRoot(t);
    const other = path.join(root, "other");
    fs.mkdirSync(other, { mode: 0o700 });
    if (level === "nab") {
      fs.symlinkSync(other, path.join(root, "nab"));
    } else {
      fs.mkdirSync(path.join(root, "nab"), { mode: 0o700 });
      fs.symlinkSync(other, path.join(root, "nab", VERSION));
    }
    const net = serving(GOOD);
    await assert.rejects(ensureBinary(options(root, { get: net.get })), /symlink/i);
    assert.strictEqual(net.seen.length, 0);
    assert.deepStrictEqual(filesUnder(other), []);
  });

  test(`a ${level} directory owned by someone else is refused alone, on a clean cache, before any request`, skip, async (t) => {
    const root = tempRoot(t);
    fs.mkdirSync(path.join(root, "nab", VERSION), { recursive: true, mode: 0o700 });
    const nab = path.join(root, "nab");
    const mine = process.getuid();
    // Only the level under test reports a stranger; the other is my own.
    const ownerOf = (dir) => (dir === (level === "nab" ? nab : path.join(nab, VERSION)) ? mine + 1 : mine);
    const net = serving(GOOD);
    await assert.rejects(ensureBinary(options(root, { get: net.get, ownerOf })), /not owned/i);
    assert.strictEqual(net.seen.length, 0);
    const allMine = serving(GOOD);
    await ensureBinary(options(root, { get: allMine.get, ownerOf: () => mine }));
    assert.strictEqual(allMine.seen.length, 1, "with both levels my own the same cache is fine");
  });
}

test("in the production configuration (no uid, no owner seam) a foreign owner is refused before any request", skip, async (t) => {
  const root = tempRoot(t);
  fs.mkdirSync(path.join(root, "nab", VERSION), { recursive: true, mode: 0o700 });
  const real = process.getuid;
  process.getuid = () => real.call(process) + 1; // everything on disk now looks foreign
  t.after(() => {
    process.getuid = real;
  });
  const net = serving(GOOD);
  await assert.rejects(ensureBinary(options(root, { get: net.get })), /not owned/i);
  assert.strictEqual(net.seen.length, 0);
});

test("with no uid given the process's own uid is used: a directory of its own passes", skip, async (t) => {
  const root = tempRoot(t);
  await ensureBinary(options(root, { get: serving(GOOD).get }));
  const quiet = offline();
  await ensureBinary(options(root, { get: quiet.get }));
  assert.strictEqual(quiet.seen.length, 0);
});

test("the temp file is 0600 and not executable until the hash matched; the final file is 0755", skip, async (t) => {
  const root = tempRoot(t);
  const seen = {};
  const hooks = {
    beforeVerify: (temp) => Object.assign(seen, { mode: mode(temp), dir: path.dirname(temp) }),
    renameFile: (temp, final) => {
      seen.atRename = mode(temp);
      fs.renameSync(temp, final);
    },
  };
  const file = await ensureBinary(options(root, { get: serving(GOOD).get, hooks }));
  assert.strictEqual(seen.mode, 0o600, "private and not runnable before verification");
  assert.strictEqual(seen.atRename, 0o755, "runnable only once verified, at the moment of rename");
  assert.strictEqual(mode(file), 0o755);
  assert.strictEqual(seen.dir, path.dirname(file), "temp file is in the final directory");
});

test("a mismatch is never made executable: the temp file is removed while still 0600", skip, async (t) => {
  const root = tempRoot(t);
  const modes = [];
  const hooks = { beforeVerify: (temp) => modes.push(mode(temp)) };
  await assert.rejects(ensureBinary(options(root, { get: serving(Buffer.from("bad")).get, hooks })), /mismatch/i);
  assert.deepStrictEqual(modes, [0o600]);
  assert.deepStrictEqual(filesUnder(root), []);
});

test("the temp file is created exclusively: a planted link at its name is not followed or overwritten", skip, async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const victim = path.join(root, "victim");
  fs.writeFileSync(victim, "keep");
  fs.symlinkSync(victim, `${file}.fixed.tmp`);
  // The design refuses on a collision (no retry at a fresh name).
  await assert.rejects(ensureBinary(options(root, { get: serving(GOOD).get, tempSuffix: () => "fixed" })));
  assert.strictEqual(fs.readFileSync(victim, "utf8"), "keep");
  assert.ok(fs.lstatSync(`${file}.fixed.tmp`).isSymbolicLink(), "the planted entry is intact");
});

test("two first starts with both transfers in flight end with one verified binary", async (t) => {
  const root = tempRoot(t);
  const hold = latch();
  const slow = () => fakeNet({ [URL]: { chunks: [GOOD], gate: [hold.promise] } });
  const nets = [slow(), slow()];
  const running = nets.map((net) => ensureBinary(options(root, { get: net.get })));
  await until(() => nets.every((net) => net.answers.length === 1), "both answers");
  assert.ok(nets.every((net) => net.seen.length === 1), "both are downloading at once");
  hold.release();
  const [a, b] = await Promise.all(running);
  assert.strictEqual(a, b);
  assert.strictEqual(sha(fs.readFileSync(a)), sha(GOOD));
  assert.deepStrictEqual(filesUnder(root), [path.join("nab", VERSION, TARGET.asset)]);
});

for (const code of ["EBUSY", "EPERM", "EEXIST"]) {
  test(`a rename that fails with ${code} because a winner is in place uses the verified winner`, async (t) => {
    const root = tempRoot(t);
    const file = cacheFile(root, VERSION, TARGET);
    let ran = false;
    const hooks = {
      renameFile: () => {
        ran = true;
        fs.writeFileSync(file, GOOD, { mode: 0o755 }); // the competitor lands first
        throw Object.assign(new Error("in use"), { code });
      },
    };
    assert.strictEqual(await ensureBinary(options(root, { get: serving(GOOD).get, hooks })), file);
    assert.ok(ran, "the rename was attempted");
    assert.deepStrictEqual(filesUnder(root), [path.join("nab", VERSION, TARGET.asset)]);
  });
}

test("a winner whose bytes do not verify is rejected, not trusted", async (t) => {
  const root = tempRoot(t);
  const file = cacheFile(root, VERSION, TARGET);
  const hooks = {
    renameFile: () => {
      fs.writeFileSync(file, "planted", { mode: 0o755 });
      throw Object.assign(new Error("busy"), { code: "EBUSY" });
    },
  };
  await assert.rejects(ensureBinary(options(root, { get: serving(GOOD).get, hooks })), /mismatch|verify/i);
  assert.deepStrictEqual(filesUnder(root), [], "nothing runnable is left");
});

test("a directory another start created a moment earlier is accepted, not an error", async (t) => {
  const root = tempRoot(t);
  const real = fs.mkdirSync;
  t.mock.method(fs, "mkdirSync", (dir, opts) => {
    real(dir, opts); // the other start won the race to create it
    if (!opts?.recursive) throw Object.assign(new Error("exists"), { code: "EEXIST" });
  });
  const file = await ensureBinary(options(root, { get: serving(GOOD).get }));
  assert.deepStrictEqual(fs.readFileSync(file), GOOD);
});
