// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// Shared fixtures for the launcher tests. The fake network stands in for
// https.get: it takes the same arguments, answers with a real Readable stream
// and a request object with the controls Node's own one has, so the code under
// test is not shaped by the fake.
const path = require("node:path");
const crypto = require("node:crypto");
const os = require("node:os");
const { EventEmitter } = require("node:events");
const { Readable } = require("node:stream");
const fs = require("node:fs");

const VERSION = "9.9.9";
const ASSET = "nab-mcp-x86_64-unknown-linux-musl";
const BASE = `https://github.com/MikkoParkkola/nab/releases/download/v${VERSION}/`;
const URL = BASE + ASSET;
const TARGET = { asset: ASSET, exe: false };

function sha(bytes) {
  const hash = crypto.createHash("sha256");
  hash.update(bytes);
  return hash.digest("hex");
}
const sumsFor = (bytes, asset = ASSET) => `${sha(bytes)}  ${asset}\n`;
const GOOD = Buffer.from("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$NAB_TEST_OUT\"\nexit 0\n");

// One answer: statusCode, headers, and a body that is only read when the
// consumer asks, so `consumed` shows how much of it was ever taken.
class Answer extends Readable {
  constructor(entry, net) {
    super();
    this.statusCode = entry.status ?? 200;
    this.headers = entry.location ? { location: entry.location } : {};
    this.queue = [...(entry.chunks ?? [])];
    this.entry = entry;
    this.net = net;
    this.complete = false;
  }

  _read() {
    if (this.queue.length) {
      this.net.consumed += 1;
      const piece = this.queue.shift();
      const release = this.entry.gate?.[this.net.consumed - 1];
      if (release) release.then(() => this.push(piece));
      else this.push(piece);
    } else if (this.entry.hang) {
      // never ends
    } else if (this.entry.cut) {
      this.destroy(); // premature close: no end event
    } else {
      this.complete = true;
      this.push(null);
    }
  }
}

// table[url] = { status, location, chunks, hang, cut, headerDelay, gate }
//   headerDelay: ms (on the possibly mocked timer) before the headers arrive
//   gate: promises, one per chunk, that must settle before that chunk flows
function fakeNet(table) {
  const net = { seen: [], consumed: 0, answers: [], requests: [] };
  net.get = (url, ...rest) => {
    const onAnswer = rest.find((arg) => typeof arg === "function");
    net.seen.push(String(url));
    const request = new EventEmitter();
    request.timeouts = [];
    request.destroy = (error) => {
      request.destroyed = true;
      if (error) setImmediate(() => request.emit("error", error));
    };
    request.setTimeout = (ms) => request.timeouts.push(ms);
    request.end = () => {};
    net.requests.push(request);
    const deliver = () => {
      if (request.destroyed) return;
      const entry = table[String(url)];
      if (!entry) {
        request.emit("error", new Error(`unexpected request ${url}`));
        return;
      }
      const answer = new Answer(entry, net);
      net.answers.push(answer);
      onAnswer(answer);
    };
    const wait = table[String(url)]?.headerDelay;
    if (wait) setTimeout(deliver, wait);
    else setImmediate(deliver);
    return request;
  };
  return net;
}

const serving = (bytes, url = URL) => fakeNet({ [url]: { chunks: [bytes] } });

// A network that records every attempt and refuses it.
function offline() {
  const net = { seen: [], consumed: 0 };
  net.get = (url) => {
    net.seen.push(String(url));
    throw new Error("the network was used");
  };
  return net;
}

// A temp directory removed when the test ends (node:test context `t`).
const tempRoot = (t) => {
  // Resolved, so paths the launcher builds from its realpath compare equal.
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "nab-launcher-test-")));
  // Windows can hold a directory briefly after the child that used it exits.
  t.after(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }));
  return dir;
};

// Every file under dir, relative: shows what a refused run left behind.
function filesUnder(dir) {
  const found = [];
  const visit = (current) => {
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) visit(full);
      else found.push(path.relative(dir, full));
    }
  };
  if (fs.existsSync(dir)) visit(dir);
  return found.sort();
}

// A promise and the function that settles it: a barrier for the tests.
function latch() {
  let release;
  const promise = new Promise((done) => {
    release = done;
  });
  return { promise, release };
}

// Waits for a condition with an upper bound, so a broken implementation fails
// the test instead of hanging the job. Polls on setImmediate (not the clock
// the tests may mock) and measures with Date.
async function until(condition, what = "condition", limitMs = 10_000) {
  const start = Date.now();
  while (!(await condition())) {
    if (Date.now() - start > limitMs) throw new Error(`timed out waiting for ${what}`);
    await new Promise((done) => setImmediate(done));
  }
}

module.exports = {
  VERSION, ASSET, BASE, URL, TARGET, GOOD,
  sha, sumsFor, fakeNet, serving, offline, tempRoot, filesUnder, latch, until,
};
