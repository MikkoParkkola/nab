#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// A stand-in for nab-mcp: tells the test when it is ready (a file), records
// the signal it got and the arguments it was given, and exits with a code the
// test can tell apart. Stdin closing ends it, like the real server.
const fs = require("node:fs");

const dir = process.env.NAB_TEST_DIR;
fs.writeFileSync(`${dir}/args`, JSON.stringify(process.argv.slice(2)));
for (const [name, code] of [["SIGTERM", 41], ["SIGINT", 42], ["SIGHUP", 43]]) {
  process.on(name, () => {
    fs.writeFileSync(`${dir}/signal`, name);
    process.exit(code);
  });
}
process.stdin.on("end", () => {
  fs.writeFileSync(`${dir}/stdin-closed`, "yes");
  process.exit(44);
});
process.stdin.resume();
fs.writeFileSync(`${dir}/pid`, String(process.pid));
fs.writeFileSync(`${dir}/ready`, "yes");
