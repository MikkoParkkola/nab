// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The download safeguards, driven through the real downloader with the fake
// network beneath it: hosts, redirects, size cap, deadline, premature close.
const test = require("node:test");
const assert = require("node:assert");
const { download, isAllowedUrl } = require("../lib/core.js");
const { URL, GOOD, fakeNet } = require("./helpers.js");

const ASSET_HOST = "https://release-assets.githubusercontent.com/a/b?sig=1";
const HOSTS = ["github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com"];

test("only https on exactly GitHub's release hosts is allowed", () => {
  for (const host of HOSTS) assert.ok(isAllowedUrl(`https://${host}/x`), host);
  const bad = [
    "http://github.com/x",
    "https://github.com.evil.example/x",
    "https://evilgithub.com/x",
    "https://github.com@evil.example/x",
    "https://evil.example/github.com",
    "https://github.com:8443/x",
    "https://github.com./x",
    "https://GITHUB.COM.evil.example/x",
    "not a url",
    "",
  ];
  for (const host of HOSTS) {
    bad.push(`https://evil${host}/x`, `https://${host}.evil.example/x`, `https://x.${host}/x`);
  }
  for (const url of bad) assert.ok(!isAllowedUrl(url), url);
  assert.ok(isAllowedUrl("https://GitHub.com/x"), "host case does not matter to the URL parser");
});

test("redirect statuses 301, 302, 303, 307 and 308 are followed to an allowed host", async () => {
  for (const status of [301, 302, 303, 307, 308]) {
    const net = fakeNet({ [URL]: { status, location: ASSET_HOST }, [ASSET_HOST]: { chunks: [GOOD] } });
    assert.deepStrictEqual(await download(URL, { get: net.get }), GOOD, String(status));
  }
});

test("a relative redirect resolves against the current URL", async () => {
  const next = "https://github.com/MikkoParkkola/nab/releases/other";
  const net = fakeNet({ [URL]: { status: 302, location: "/MikkoParkkola/nab/releases/other" }, [next]: { chunks: [GOOD] } });
  assert.deepStrictEqual(await download(URL, { get: net.get }), GOOD);
});

test("a redirect without a Location is an error", async () => {
  const net = fakeNet({ [URL]: { status: 302 } });
  await assert.rejects(download(URL, { get: net.get }), /location|redirect/i);
});

test("a redirect to another host, or down to http, is refused and never requested", async () => {
  for (const target of ["https://evil.example/payload", "http://github.com/x", "https://github.com:8443/x"]) {
    const net = fakeNet({ [URL]: { status: 302, location: target }, [target]: { chunks: [GOOD] } });
    await assert.rejects(download(URL, { get: net.get }), /not an allowed download host/i, target);
    assert.deepStrictEqual(net.seen, [URL], target);
  }
});

test("exactly five redirects succeed; the sixth is not followed", async () => {
  const chain = (hops) => {
    const table = {};
    let from = URL;
    for (let i = 0; i < hops; i++) {
      const to = `https://github.com/MikkoParkkola/nab/hop/${i}`;
      table[from] = { status: 302, location: to };
      from = to;
    }
    table[from] = { chunks: [GOOD] };
    return table;
  };
  const five = fakeNet(chain(5));
  assert.deepStrictEqual(await download(URL, { get: five.get }), GOOD);
  assert.strictEqual(five.seen.length, 6);
  const six = fakeNet(chain(6));
  await assert.rejects(download(URL, { get: six.get }), /too many redirects/i);
  assert.strictEqual(six.seen.length, 6, "the seventh request is never made");
  const loop = fakeNet({ [URL]: { status: 302, location: URL } });
  await assert.rejects(download(URL, { get: loop.get }), /too many redirects/i);
});

test("an HTTP error status is an error naming the status", async () => {
  const net = fakeNet({ [URL]: { status: 404, chunks: [Buffer.from("nope")] } });
  await assert.rejects(download(URL, { get: net.get }), /404/);
});
