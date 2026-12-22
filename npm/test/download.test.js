"use strict";

// The download safeguards, driven through the real downloader with the fake
// network beneath it: hosts, redirects, size cap, deadline, interrupted bodies.
const test = require("node:test");
const assert = require("node:assert");
const { download, isAllowedUrl, expectedSha } = require("../bin/nab-mcp.js");
const { URL, ASSET, GOOD, sha, fakeNet } = require("./helpers.js");

const ASSET_HOST = "https://release-assets.githubusercontent.com/a/b?sig=1";

test("only https on GitHub's release hosts is allowed", () => {
  for (const ok of [
    URL,
    ASSET_HOST,
    "https://objects.githubusercontent.com/github-production-release-asset/1/2",
  ]) {
    assert.ok(isAllowedUrl(ok), ok);
  }
  for (const bad of [
    "http://github.com/MikkoParkkola/nab/releases/download/v1/x",
    "https://evil.example/x",
    "https://github.com.evil.example/x",
    "https://evilgithub.com/x",
    "https://github.com@evil.example/x",
    "not a url",
  ]) {
    assert.ok(!isAllowedUrl(bad), bad);
  }
});

test("a redirect to an allowed asset host is followed", async () => {
  const net = fakeNet({
    [URL]: { status: 302, location: ASSET_HOST },
    [ASSET_HOST]: { chunks: [GOOD] },
  });
  const bytes = await download(URL, { get: net.get });
  assert.deepStrictEqual(bytes, GOOD);
});

test("a redirect to another host is refused and never requested", async () => {
  const evil = "https://evil.example/payload";
  const net = fakeNet({ [URL]: { status: 302, location: evil }, [evil]: { chunks: [GOOD] } });
  await assert.rejects(download(URL, { get: net.get }), /not an allowed download host/i);
  assert.deepStrictEqual(net.seen, [URL]);
});

test("a redirect down to http is refused", async () => {
  const net = fakeNet({ [URL]: { status: 302, location: "http://github.com/x" } });
  await assert.rejects(download(URL, { get: net.get }), /not an allowed download host/i);
});

test("a sixth redirect is refused, and a loop ends", async () => {
  const table = {};
  let from = URL;
  for (let i = 0; i < 8; i++) {
    const to = `https://github.com/MikkoParkkola/nab/hop/${i}`;
    table[from] = { status: 302, location: to };
    from = to;
  }
  const net = fakeNet(table);
  await assert.rejects(download(URL, { get: net.get }), /too many redirects/i);
  assert.strictEqual(net.seen.length, 6, "the first request and five redirects, no more");
  const loop = fakeNet({ [URL]: { status: 302, location: URL } });
  await assert.rejects(download(URL, { get: loop.get }), /too many redirects/i);
});

test("a body past the cap aborts the request", async () => {
  const net = fakeNet({ [URL]: { chunks: [Buffer.alloc(6), Buffer.alloc(6), Buffer.alloc(6)] } });
  await assert.rejects(download(URL, { get: net.get, maxBytes: 10 }), /too large|size cap/i);
});

test("the default cap is 128 MiB", async () => {
  const net = fakeNet({ [URL]: { chunks: [GOOD] } });
  const { DEFAULT_MAX_BYTES } = require("../bin/nab-mcp.js");
  assert.strictEqual(DEFAULT_MAX_BYTES, 128 * 1024 * 1024);
  assert.deepStrictEqual(await download(URL, { get: net.get }), GOOD);
});

test("a stalled body hits the deadline, redirects included", async () => {
  const net = fakeNet({
    [URL]: { status: 302, location: ASSET_HOST, delay: 20 },
    [ASSET_HOST]: { chunks: [GOOD], hang: true },
  });
  await assert.rejects(download(URL, { get: net.get, deadlineMs: 80 }), /timed out|deadline/i);
});

test("the default deadline is 90 seconds", () => {
  assert.strictEqual(require("../bin/nab-mcp.js").DEFAULT_DEADLINE_MS, 90_000);
});

test("an interrupted body is an error, not a short file", async () => {
  const net = fakeNet({ [URL]: { chunks: [GOOD.subarray(0, 4)], cut: true } });
  await assert.rejects(download(URL, { get: net.get }), /dropped|interrupted|aborted/i);
});

test("an HTTP error status is an error naming the status", async () => {
  const net = fakeNet({ [URL]: { status: 404, chunks: [Buffer.from("nope")] } });
  await assert.rejects(download(URL, { get: net.get }), /404/);
});

test("the checksum line must match the asset name exactly", () => {
  const line = `${sha(GOOD)}  ${ASSET}\n`;
  assert.strictEqual(expectedSha(line, ASSET), sha(GOOD));
  assert.throws(() => expectedSha(`${sha(GOOD)}  evil_${ASSET}\n`, ASSET), /no checksum/i);
  assert.throws(() => expectedSha(`${sha(GOOD)}  ${ASSET}.exe\n`, ASSET), /no checksum/i);
  assert.throws(() => expectedSha("", ASSET), /no checksum/i);
});
