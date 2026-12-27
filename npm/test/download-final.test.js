// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Final round, the download: no query in diagnostics, a write of zero bytes is
// an error, a late error from a finished hop is harmless, the abort listener
// goes away.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const { getEventListeners } = require("node:events");
const { download, fetchBytes, ensureBinary } = require("../lib/core.js");
const { VERSION, URL, TARGET, GOOD, sumsFor, fakeNet, serving, tempRoot, latch, until } = require("./helpers.js");

const SIGNED = "https://release-assets.githubusercontent.com/a/b?sig=SECRETSIG&X-Amz-Credential=SECRETCRED";

async function messageOf(promise) {
  try {
    await promise;
  } catch (error) {
    return error.message;
  }
  throw new Error("it did not fail");
}

test("diagnostics carry origin and path only, never a query string", async () => {
  const QURL = `${URL}?private=SECRETQUERY`;
  const cases = [
    fakeNet({ [QURL]: { status: 302, location: SIGNED }, [SIGNED]: { status: 404 } }),
    fakeNet({ [QURL]: { status: 302, location: "https://evil.example/x?token=SECRETTOKEN" } }),
    fakeNet({ [QURL]: { status: 302 } }),
    fakeNet({ [QURL]: { status: 500 } }),
  ];
  for (const net of cases) {
    const text = await messageOf(download(QURL, { get: net.get }));
    assert.ok(!/SECRET|sig=|token=|\?/.test(text), text);
  }
  const loop = { [QURL]: { status: 302, location: `${QURL}&again=SECRETLOOP` }, [`${QURL}&again=SECRETLOOP`]: { status: 302, location: QURL } };
  const text = await messageOf(download(QURL, { get: fakeNet(loop).get }));
  assert.ok(!/SECRET|again=|\?/.test(text), text);
});

test("a write that takes zero bytes with bytes pending is an I/O error, not a retry", async (t) => {
  const root = tempRoot(t);
  let calls = 0;
  t.mock.method(fs, "writeSync", () => {
    calls += 1;
    if (calls > 100) throw new Error("looped: the write was retried");
    return 0;
  });
  const text = await messageOf(ensureBinary({
    version: VERSION, target: TARGET, checksums: sumsFor(GOOD), cacheRoot: root, get: serving(GOOD).get,
  }));
  assert.ok(!/looped/.test(text), text);
  assert.match(text, /write/i);
  assert.strictEqual(calls, 1);
});

test("a late error from a finished redirect request does not fail the active hop", async () => {
  const hold = latch();
  const net = fakeNet({
    [URL]: { status: 302, location: SIGNED },
    [SIGNED]: { chunks: [GOOD], gate: [hold.promise] },
  });
  const running = download(URL, { get: net.get });
  await until(() => net.answers.length === 2, "the second hop's answer");
  net.requests[0].emit("error", new Error("late reset of the first hop"));
  hold.release();
  assert.deepStrictEqual(await running, GOOD);
});

test("the abort listener is removed when the transfer settles, success or failure", async () => {
  const signal = new AbortController().signal;
  await fetchBytes(URL, { get: serving(GOOD).get, signal }, () => {});
  assert.strictEqual(getEventListeners(signal, "abort").length, 0);
  await assert.rejects(fetchBytes(URL, { get: fakeNet({ [URL]: { status: 404 } }).get, signal }, () => {}));
  assert.strictEqual(getEventListeners(signal, "abort").length, 0);
});
