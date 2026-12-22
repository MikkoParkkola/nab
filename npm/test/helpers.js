"use strict";

// Shared fixtures for the launcher tests: a fake network placed under the real
// downloader (it stands in for https.get, nothing above it), and small builders.
const path = require("node:path");
const crypto = require("node:crypto");
const os = require("node:os");
const { EventEmitter } = require("node:events");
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
const GOOD = Buffer.from("#!/bin/sh\nexit 0\n");

// The answer object the downloader sees, built from one table entry.
function answerFor(entry) {
  const answer = new EventEmitter();
  return Object.assign(answer, {
    statusCode: entry.status ?? 200,
    headers: entry.location ? { location: entry.location } : {},
    resume() {},
    destroy() {
      answer.destroyed = true;
    },
  });
}

// What one answer does after the downloader has its callback.
async function play(answer, entry) {
  if (entry.delay) await new Promise((done) => setTimeout(done, entry.delay));
  for (const piece of entry.chunks ?? []) {
    if (answer.destroyed) return;
    answer.emit("data", piece);
  }
  if (entry.hang || answer.destroyed) return;
  if (entry.cut) answer.emit("error", new Error("connection dropped"));
  else answer.emit("end");
}

// table[url] = { status, location, chunks: [Buffer], hang, cut, delay }
//   hang: never ends; cut: the connection drops after the chunks.
function fakeNet(table) {
  const seen = [];
  const get = (url, onAnswer) => {
    seen.push(url);
    const request = new EventEmitter();
    request.destroy = () => {
      request.destroyed = true;
    };
    setImmediate(() => {
      const entry = table[url];
      if (!entry) {
        request.emit("error", new Error(`unexpected request ${url}`));
        return;
      }
      const answer = answerFor(entry);
      onAnswer(answer);
      play(answer, entry);
    });
    return request;
  };
  return { get, seen };
}

const serving = (bytes, url = URL) => fakeNet({ [url]: { chunks: [bytes] } });

// A transport that must never be reached (offline run, refused run).
const offline = () => ({
  get() {
    throw new Error("the network was used");
  },
  seen: [],
});

const tempRoot = () => fs.mkdtempSync(path.join(os.tmpdir(), "nab-launcher-test-"));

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

module.exports = {
  VERSION, ASSET, BASE, URL, TARGET, GOOD,
  sha, sumsFor, fakeNet, serving, offline, tempRoot, filesUnder,
};
