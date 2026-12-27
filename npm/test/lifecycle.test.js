// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Lifecycle: a cancel during the first download, stale temp files, and a
// deadline that also holds when the work finishes late.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { EventEmitter } = require("node:events");
const core = require("../lib/core.js");
const { VERSION, URL, TARGET, GOOD, sumsFor, fakeNet, serving, tempRoot, filesUnder, until } = require("./helpers.js");

const setup = (root, extra = {}) => ({
  version: VERSION,
  target: TARGET,
  checksums: sumsFor(GOOD),
  cacheRoot: root,
  ...extra,
});

for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143], ["SIGHUP", 129]]) {
  test(`${signal} during the first download aborts it, removes the temp file and exits ${code}`, async (t) => {
    const root = tempRoot(t);
    const net = fakeNet({ [URL]: { chunks: [GOOD], hang: true } });
    const proc = new EventEmitter();
    const exits = [];
    const spawned = [];
    const running = core.run({
      argv: [], env: {}, platform: "linux", arch: "x64", version: VERSION, checksums: sumsFor(GOOD),
      cacheRoot: root, get: net.get, spawn: (...args) => spawned.push(args), exit: (c) => exits.push(c),
      stderr: () => {}, proc,
    });
    await until(() => net.answers.length === 1 && net.consumed >= 1, "the download to be under way");
    proc.emit(signal);
    await until(() => exits.length > 0, "the launcher to exit");
    await running;
    assert.deepStrictEqual(exits, [code]);
    assert.deepStrictEqual(spawned, []);
    assert.ok(net.answers[0].destroyed);
    assert.deepStrictEqual(filesUnder(root), []);
    assert.strictEqual(proc.listenerCount(signal), 0, "the launcher's handlers are gone");
  });
}

test("stale temp files of ours are removed at start; fresh ones and other names are not", async (t) => {
  const root = tempRoot(t);
  const dir = path.join(root, "nab", VERSION);
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const stale = path.join(dir, `${TARGET.asset}.deadbeef.tmp`);
  const fresh = path.join(dir, `${TARGET.asset}.cafe01.tmp`);
  const other = path.join(dir, "other.deadbeef.tmp");
  for (const file of [stale, fresh, other]) fs.writeFileSync(file, "x", { mode: 0o600 });
  const old = new Date(Date.now() - 25 * 60 * 60 * 1000); // a day: no live download is that old
  const hours = new Date(Date.now() - 3 * 60 * 60 * 1000); // a sleeping machine could hold this one
  const recent = path.join(dir, `${TARGET.asset}.beef02.tmp`);
  fs.writeFileSync(recent, "x", { mode: 0o600 });
  fs.utimesSync(recent, hours, hours);
  fs.utimesSync(stale, old, old);
  fs.utimesSync(other, old, old);
  await core.ensureBinary(setup(root, { get: serving(GOOD).get }));
  assert.ok(!fs.existsSync(stale), "the stale temp file was removed");
  assert.ok(fs.existsSync(recent), "three hours old may still be a live download after a sleep");
  assert.ok(fs.existsSync(fresh), "a fresh one may belong to a running start");
  assert.ok(fs.existsSync(other), "a name that is not ours is left alone");
});

test("success is refused when the monotonic clock says the deadline was passed", async (t) => {
  const root = tempRoot(t);
  const ticks = [0, 100_000]; // start, then completion: 100 s on a 90 s deadline
  const clock = () => ticks.shift() ?? 100_000;
  await assert.rejects(
    core.ensureBinary(setup(root, { get: serving(GOOD).get, limits: { clock } })),
    /timed out|deadline/i,
  );
  assert.deepStrictEqual(filesUnder(root), []);
});
