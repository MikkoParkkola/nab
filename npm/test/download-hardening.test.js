// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Redirect answers are cancelled and cannot throw later; a transport that
// throws at once is an error, not a crash; URLs with credentials are refused.
const test = require("node:test");
const assert = require("node:assert");
const { download, isAllowedUrl } = require("../lib/core.js");
const { URL, GOOD, fakeNet } = require("./helpers.js");

const ASSET_HOST = "https://release-assets.githubusercontent.com/a/b?sig=1";

test("a URL carrying a user name or password is not allowed", () => {
  for (const url of ["https://user@github.com/x", "https://user:secret@github.com/x", "https://:secret@github.com/x"]) {
    assert.ok(!isAllowedUrl(url), url);
  }
});

test("the answer to a redirect is destroyed, and a reset on it afterwards cannot throw", async () => {
  const net = fakeNet({ [URL]: { status: 302, location: ASSET_HOST }, [ASSET_HOST]: { chunks: [GOOD] } });
  const bytes = await download(URL, { get: net.get });
  assert.deepStrictEqual(bytes, GOOD);
  assert.ok(net.answers[0].destroyed, "the redirect's answer was cancelled, not just resumed");
  assert.doesNotThrow(() => net.answers[0].emit("error", new Error("connection reset")));
});

test("a transport that throws at once makes the download fail, with the reason", async () => {
  const get = () => {
    throw new Error("socket exploded");
  };
  await assert.rejects(download(URL, { get }), /socket exploded/);
});
