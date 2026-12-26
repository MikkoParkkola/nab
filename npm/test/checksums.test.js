// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The checksum file parser, against a copy of a real release's file (v0.14.0):
// not only lines the tests build themselves.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const { expectedSha, targetFor } = require("../lib/core.js");

const real = fs.readFileSync(path.join(__dirname, "fixtures", "release-v0.14.0-checksums-sha256.txt"), "utf8");
const KNOWN = {
  "nab-mcp-x86_64-unknown-linux-musl": "c2ac70b8a4bafd53daa717b134cd04d9cae9fabaa7b30d59931df59a22d57995",
  "nab-mcp-aarch64-apple-darwin": "422934ba8100c5cf9e34d7dc0c5853e024400a002c7e37985fa214938aa3196d",
  "nab-mcp-x86_64-pc-windows-msvc.exe": "7c05b1874def17267dea9e9c96edd8b342e597416aa54fbb85d34f577a33e46a",
};

test("the real release file gives the published hash for the launcher's assets", () => {
  for (const [asset, hash] of Object.entries(KNOWN)) assert.strictEqual(expectedSha(real, asset), hash, asset);
});

test("every host the launcher supports has a line in the real release file", () => {
  const hosts = [["darwin", "arm64"], ["darwin", "x64"], ["linux", "x64"], ["linux", "arm64"], ["win32", "x64"]];
  for (const [platform, arch] of hosts) {
    const { asset } = targetFor(platform, arch);
    assert.match(expectedSha(real, asset), /^[0-9a-f]{64}$/, asset);
  }
});

test("the CLI binary of the same target is a different line from the MCP binary", () => {
  assert.notStrictEqual(expectedSha(real, "nab-x86_64-unknown-linux-musl"), KNOWN["nab-mcp-x86_64-unknown-linux-musl"]);
});

test("a name without its .exe, or with a prefix or suffix added, is not found", () => {
  for (const name of [
    "nab-mcp-x86_64-pc-windows-msvc",
    "nab-mcp-x86_64-unknown-linux-musl.exe",
    "xnab-mcp-x86_64-unknown-linux-musl",
    "nab-mcp-x86_64-unknown-linux-mus",
    "",
  ]) {
    assert.throws(() => expectedSha(real, name), /no checksum/i, name);
  }
});

test("CRLF line endings, the binary-mode marker and upper-case hex are read", () => {
  const hash = KNOWN["nab-mcp-aarch64-apple-darwin"];
  const crlf = real.replace(/\n/g, "\r\n");
  assert.strictEqual(expectedSha(crlf, "nab-mcp-aarch64-apple-darwin"), hash);
  const star = `${hash}  *nab-mcp-aarch64-apple-darwin\n`;
  assert.strictEqual(expectedSha(star, "nab-mcp-aarch64-apple-darwin"), hash);
  const upper = `${hash.toUpperCase()}  nab-mcp-aarch64-apple-darwin\n`;
  assert.strictEqual(expectedSha(upper, "nab-mcp-aarch64-apple-darwin"), hash);
});

test("a hash that is not 64 hex digits is not a line", () => {
  const short = "abc123  nab-mcp-aarch64-apple-darwin\n";
  const long = `${"0".repeat(65)}  nab-mcp-aarch64-apple-darwin\n`;
  assert.throws(() => expectedSha(short, "nab-mcp-aarch64-apple-darwin"), /no checksum/i);
  assert.throws(() => expectedSha(long, "nab-mcp-aarch64-apple-darwin"), /no checksum/i);
});

test("two different hashes for one name are refused as ambiguous; an exact repeat is fine", () => {
  const name = "nab-mcp-aarch64-apple-darwin";
  const a = "a".repeat(64);
  const b = "b".repeat(64);
  assert.throws(() => expectedSha(`${a}  ${name}\n${b}  ${name}\n`, name), /duplicate|ambiguous/i);
  assert.strictEqual(expectedSha(`${a}  ${name}\n${a}  ${name}\n`, name), a);
});

test("an empty or missing file has no checksum for anything", () => {
  assert.throws(() => expectedSha("", "nab-mcp-aarch64-apple-darwin"), /no checksum/i);
  assert.throws(() => expectedSha(undefined, "nab-mcp-aarch64-apple-darwin"), /no checksum|checksums/i);
});
