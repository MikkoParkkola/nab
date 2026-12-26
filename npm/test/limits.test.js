// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Size cap, deadline and premature close, through the real downloader. The
// body is handed to a callback chunk by chunk (as it is when written to the
// cache), so the default cap is exercised without holding 128 MiB.
const test = require("node:test");
const assert = require("node:assert");
const { fetchBytes, download, DEFAULT_MAX_BYTES, DEFAULT_DEADLINE_MS } = require("../lib/core.js");
const { URL, GOOD, fakeNet, until } = require("./helpers.js");

const ASSET_HOST = "https://release-assets.githubusercontent.com/a/b?sig=1";
const MIB = 1024 * 1024;

test("with no option given the cap is 128 MiB: the stream is cancelled when it is crossed", async () => {
  const one = Buffer.alloc(MIB); // one buffer, handed out 200 times
  const net = fakeNet({ [URL]: { chunks: Array.from({ length: 200 }, () => one) } });
  let seen = 0;
  await assert.rejects(fetchBytes(URL, { get: net.get }, (piece) => (seen += piece.length)), /too large|size cap/i);
  assert.ok(seen <= 128 * MIB, `no byte past the cap reached the consumer (${seen})`);
  assert.ok(net.answers[0].destroyed, "the answer was cancelled");
  // The cap is crossed by chunk 129; a Readable may have pulled one more ahead.
  assert.ok(net.consumed <= 130, `later chunks were never read (${net.consumed} of 200)`);
  assert.strictEqual(DEFAULT_MAX_BYTES, 128 * MIB);
});

test("a body of exactly the cap is accepted, one byte more is not", async () => {
  const exact = fakeNet({ [URL]: { chunks: [Buffer.alloc(6), Buffer.alloc(4)] } });
  assert.strictEqual(await fetchBytes(URL, { get: exact.get, maxBytes: 10 }, () => {}), 10);
  const over = fakeNet({ [URL]: { chunks: [Buffer.alloc(6), Buffer.alloc(5)] } });
  await assert.rejects(fetchBytes(URL, { get: over.get, maxBytes: 10 }, () => {}), /too large|size cap/i);
  assert.ok(over.answers[0].destroyed);
});

test("an interrupted body settles with an error, never a short success", async () => {
  const net = fakeNet({ [URL]: { chunks: [GOOD.subarray(0, 4)], cut: true } });
  await assert.rejects(download(URL, { get: net.get }), /closed|dropped|interrupted|aborted|incomplete/i);
});

test("the deadline is 90 seconds when no option is given, and covers headers, hops and body", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const net = fakeNet({
    [URL]: { status: 302, location: ASSET_HOST, headerDelay: 40_000 },
    [ASSET_HOST]: { chunks: [GOOD], hang: true, headerDelay: 40_000 },
  });
  let outcome;
  const running = download(URL, { get: net.get }).then(
    () => (outcome = "resolved"),
    (error) => (outcome = error),
  );
  await until(() => net.requests.length === 1, "the first request");
  t.mock.timers.tick(40_000); // first hop's headers arrive, 40 s spent
  await until(() => net.requests.length === 2, "the redirected request");
  t.mock.timers.tick(40_000); // second hop's headers arrive, 80 s spent
  await until(() => net.answers.length === 2, "the second answer");
  assert.strictEqual(outcome, undefined, "still waiting at 80 s: a fresh timer per hop would have reset");
  t.mock.timers.tick(10_001); // the body never ends: 90 s since the first request
  await running;
  assert.match(String(outcome?.message), /timed out|deadline/i);
  assert.ok(net.answers.at(-1).destroyed || net.requests.at(-1).destroyed, "the transfer was cancelled");
  assert.strictEqual(DEFAULT_DEADLINE_MS, 90_000);
});

test("a stalled first answer (headers never come) is cut at the deadline", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const net = fakeNet({ [URL]: { chunks: [GOOD], headerDelay: 1_000_000 } });
  const running = download(URL, { get: net.get, deadlineMs: 5_000 }).then(
    () => "resolved",
    (error) => error,
  );
  await until(() => net.requests.length === 1, "the request");
  t.mock.timers.tick(5_001);
  const outcome = await running;
  assert.match(String(outcome.message), /timed out|deadline/i);
  assert.ok(net.requests[0].destroyed, "the request was cancelled");
});
