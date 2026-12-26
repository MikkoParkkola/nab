// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Test-only network stub, loaded with `node --require` BELOW the shipped
// launcher: it replaces https.get, so the shipped file needs no test seam.
// NAB_TEST_NET is a JSON file: { "<url>": { status, location, bodyFile, hang,
// waitForRequests } }. Every request URL is appended to NAB_TEST_NET_LOG.
const fs = require("node:fs");
const https = require("node:https");
const { EventEmitter } = require("node:events");
const { Readable } = require("node:stream");

const table = JSON.parse(fs.readFileSync(process.env.NAB_TEST_NET, "utf8"));
const log = process.env.NAB_TEST_NET_LOG;
const requestsSoFar = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8").split("\n").filter(Boolean).length : 0);

https.get = (url, ...rest) => {
  const onAnswer = rest.find((arg) => typeof arg === "function");
  const key = String(url);
  fs.appendFileSync(log, `${key}\n`);
  const request = new EventEmitter();
  Object.assign(request, { destroy() {}, setTimeout() {}, end() {} });
  const entry = table[key];
  setImmediate(async () => {
    if (!entry) return request.emit("error", new Error(`unexpected request ${key}`));
    // A barrier across processes: answer only once N requests were logged
    // (bounded: a missing peer fails the run instead of hanging it).
    const started = Date.now();
    while (entry.waitForRequests && requestsSoFar() < entry.waitForRequests) {
      if (Date.now() - started > 10_000) return request.emit("error", new Error("the other process never asked"));
      await new Promise((done) => setImmediate(done));
    }
    const body = entry.bodyFile ? fs.readFileSync(entry.bodyFile) : null;
    const answer = new Readable({ read() {} });
    answer.statusCode = entry.status ?? 200;
    answer.headers = entry.location ? { location: entry.location } : {};
    onAnswer(answer);
    if (body) answer.push(body);
    if (!entry.hang) answer.push(null);
  });
  return request;
};
