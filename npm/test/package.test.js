// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The shape of the package and the platform table.
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const core = require("../lib/core.js");

const manifest = JSON.parse(fs.readFileSync(path.join(__dirname, "..", "package.json"), "utf8"));

test("the package has no scripts, dependencies, os, cpu, main or exports; it ships three code files and six licence files and a bin", () => {
  for (const field of ["scripts", "dependencies", "devDependencies", "optionalDependencies", "os", "cpu", "main", "exports"]) {
    assert.ok(!(field in manifest), `${field} must not be present`);
  }
  assert.deepStrictEqual(manifest.files, [
    "bin/nab-mcp.js", "lib/core.js", "checksums-sha256.txt",
    "LICENSE", "NOTICE", "THIRD-PARTY-LICENSES", "COPYRIGHT-library.html",
  ]);
  assert.deepStrictEqual(manifest.bin, { "nab-mcp": "bin/nab-mcp.js" });
  assert.strictEqual(manifest.name, "@mikkoparkkola/nab");
  assert.match(manifest.engines.node, />=\s*18/);
});

test("every supported host maps to one asset; Linux is always musl", () => {
  const cases = [
    ["darwin", "arm64", "nab-mcp-aarch64-apple-darwin"],
    ["darwin", "x64", "nab-mcp-x86_64-apple-darwin"],
    ["linux", "x64", "nab-mcp-x86_64-unknown-linux-musl"],
    ["linux", "arm64", "nab-mcp-aarch64-unknown-linux-musl"],
    ["win32", "x64", "nab-mcp-x86_64-pc-windows-msvc.exe"],
  ];
  for (const [platform, arch, asset] of cases) {
    assert.strictEqual(core.targetFor(platform, arch).asset, asset, `${platform} ${arch}`);
  }
  assert.strictEqual(core.targetFor("win32", "x64").exe, true);
  assert.strictEqual(core.targetFor("linux", "x64").exe, false);
});

test("an unsupported host is named in the error, not guessed", () => {
  for (const [platform, arch] of [["win32", "arm64"], ["freebsd", "x64"], ["linux", "ia32"], ["darwin", "ppc"], ["linux", "riscv64"]]) {
    assert.throws(() => core.targetFor(platform, arch), (error) => {
      assert.match(error.message, new RegExp(platform));
      assert.strictEqual(error.code, "UNSUPPORTED");
      return true;
    });
  }
});
