// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// What the shell-script fixture does, for hosts without a shell: the stand-in
// "nab-mcp" is a copy of node.exe that runs this file. It writes its own
// arguments (not node's, not this file's) one per line to NAB_TEST_OUT.
const fs = require("node:fs");

fs.writeFileSync(process.env.NAB_TEST_OUT, process.argv.slice(2).map((arg) => `${arg}\n`).join("") || "\n");
