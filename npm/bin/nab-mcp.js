#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The launcher the plugin starts through npx. Everything it decides is fixed
// here or in lib/core.js: the version is this package's own, the checksums are
// the file shipped beside it, the only download host is GitHub's release hosts.
// It reads NAB_MCP_BIN (the user's own binary) and the cache variables, and
// nothing else from the environment; arguments go to the child untouched.
const fs = require("node:fs");
const path = require("node:path");
const https = require("node:https");
const childProcess = require("node:child_process");
const core = require("../lib/core.js");

const root = path.join(__dirname, "..");
const version = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8")).version;

let checksums;
try {
  checksums = fs.readFileSync(path.join(root, "checksums-sha256.txt"), "utf8");
} catch {
  checksums = undefined; // a package without its checksums refuses to download
}

core.run({
  argv: process.argv.slice(2),
  env: process.env,
  platform: process.platform,
  arch: process.arch,
  version,
  checksums,
  get: https.get,
  spawn: childProcess.spawn,
  exit: (code) => process.exit(code),
  stderr: (text) => process.stderr.write(text),
  proc: process,
});
