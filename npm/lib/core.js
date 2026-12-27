// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"use strict";

// The injectable core of the launcher. bin/nab-mcp.js wires the real transport,
// the bundled checksums, the package version, the real spawn and the process.
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const crypto = require("node:crypto");

const RELEASES = "https://github.com/MikkoParkkola/nab/releases";
const ALLOWED_HOSTS = new Set(["github.com", "release-assets.githubusercontent.com", "objects.githubusercontent.com"]);
const MAX_REDIRECTS = 5;
const DEFAULT_MAX_BYTES = 128 * 1024 * 1024;
const DEFAULT_DEADLINE_MS = 90_000;

// ---- platform, names, paths ------------------------------------------------

const TARGETS = {
  "darwin arm64": { asset: "nab-mcp-aarch64-apple-darwin", exe: false },
  "darwin x64": { asset: "nab-mcp-x86_64-apple-darwin", exe: false },
  "linux x64": { asset: "nab-mcp-x86_64-unknown-linux-musl", exe: false },
  "linux arm64": { asset: "nab-mcp-aarch64-unknown-linux-musl", exe: false },
  "win32 x64": { asset: "nab-mcp-x86_64-pc-windows-msvc.exe", exe: true },
};

function targetFor(platform, arch) {
  const target = TARGETS[`${platform} ${arch}`];
  if (!target) {
    throw Object.assign(new Error(`nab has no download for ${platform} ${arch}`), { code: "UNSUPPORTED" });
  }
  return target;
}

function cacheFile(cacheRoot, version, target) {
  return path.join(cacheRoot, "nab", version, target.asset);
}

function defaultCacheRoot({ platform, env, home }) {
  if (platform === "win32") return env.LOCALAPPDATA || path.join(home, "AppData", "Local");
  if (platform === "darwin") return path.join(home, "Library", "Caches");
  return env.XDG_CACHE_HOME || path.join(home, ".cache");
}

// ---- checksum file ---------------------------------------------------------

function expectedSha(text, name) {
  if (typeof text !== "string") throw new Error("no checksums are bundled with this package");
  const found = new Set();
  for (const line of text.split(/\r?\n/)) {
    const m = line.trim().match(/^([0-9a-fA-F]{64})[ \t]+\*?(.+)$/);
    if (m && m[2] === name) found.add(m[1].toLowerCase());
  }
  if (found.size === 0) throw new Error(`no checksum for ${name} in the bundled checksums`);
  if (found.size > 1) throw new Error(`ambiguous: duplicate checksum lines for ${name}`);
  return [...found][0];
}

// ---- where a download may come from ----------------------------------------

function isAllowedUrl(url) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  return parsed.protocol === "https:" && parsed.port === "" && !parsed.username && !parsed.password && ALLOWED_HOSTS.has(parsed.hostname);
}

// ---- the download: hosts, redirects, size cap, one deadline ----------------

const REDIRECTS = new Set([301, 302, 303, 307, 308]);

// An address as a diagnostic may show it: origin and path, never a query
// (release-asset redirects carry signed parameters; MCP clients capture stderr).
function shown(address) {
  try {
    const parsed = new URL(address);
    return `${parsed.origin}${parsed.pathname}`;
  } catch {
    return "an unreadable address";
  }
}

// Streams the body of `url` to onChunk and resolves with its length. One timer
// covers the whole transfer, redirects included. Past maxBytes the answer is
// destroyed at once and later chunks are never read.
function fetchBytes(url, { get, maxBytes = DEFAULT_MAX_BYTES, deadlineMs = DEFAULT_DEADLINE_MS, signal, clock = () => performance.now() }, onChunk) {
  return new Promise((resolve, reject) => {
    const started = clock();
    let request = null;
    let answer = null;
    let settled = false;
    const finish = (error, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener("abort", cancel);
      if (error) {
        error.download = true;
        answer?.destroy?.();
        request?.destroy?.();
        reject(error);
      } else {
        resolve(value);
      }
    };
    const timer = setTimeout(() => finish(new Error(`the download timed out (deadline of ${deadlineMs} ms)`)), deadlineMs);
    const cancel = () => finish(Object.assign(new Error("the download was cancelled"), { cancelled: true }));
    if (signal?.aborted) return cancel();
    signal?.addEventListener("abort", cancel, { once: true });

    const step = (target, hops) => {
      if (!isAllowedUrl(target)) return finish(new Error(`${shown(target)} is not an allowed download host`));
      try {
        const mine = get(target, (res) => {
          if (REDIRECTS.has(res.statusCode)) {
            res.on("error", () => {}); // a reset of a finished hop must never be uncaught
            res.destroy();
            const location = res.headers.location;
            if (!location) return finish(new Error(`a redirect without a Location from ${shown(target)}`));
            if (hops >= MAX_REDIRECTS) return finish(new Error(`too many redirects downloading ${shown(url)}`));
            let next;
            try {
              next = new URL(location, target).toString();
            } catch {
              return finish(new Error(`an invalid redirect from ${shown(target)}`));
            }
            return step(next, hops + 1);
          }
          answer = res;
          res.on("error", (error) => finish(error));
          if (res.statusCode !== 200) {
            res.resume();
            return finish(new Error(`the download failed: HTTP ${res.statusCode} from ${shown(target)}`));
          }
          let total = 0;
          res.on("data", (piece) => {
            total += piece.length;
            if (total > maxBytes) return finish(new Error(`the download is too large (past the size cap of ${maxBytes} bytes)`));
            try {
              onChunk(piece);
            } catch (error) {
              finish(error);
            }
          });
          res.on("end", () => {
            // The work itself may have run late (a slow disk) with the timer unable to fire.
            if (clock() - started > deadlineMs) finish(new Error(`the download timed out (deadline of ${deadlineMs} ms)`));
            else finish(null, total);
          });
          res.on("close", () => finish(new Error("the connection closed before the whole body arrived")));
        });
        request = mine;
        // Only the current hop's request may fail the transfer; a late error of a
        // finished redirect request is harmless.
        mine.on("error", (error) => {
          if (request === mine) finish(error);
        });
      } catch (error) {
        finish(error); // a transport that throws at once
      }
    };
    step(url, 0);
  });
}

async function download(url, options) {
  const pieces = [];
  await fetchBytes(url, options, (piece) => pieces.push(Buffer.from(piece)));
  return Buffer.concat(pieces);
}

// ---- the cache: private directories, owners, no links -----------------------

const posix = process.platform !== "win32";

// Makes sure `dir` is a real directory of the current user, creating it 0700.
function privateDir(dir, uid, ownerOf) {
  let info = fs.lstatSync(dir, { throwIfNoEntry: false });
  if (info?.isSymbolicLink()) throw new Error(`refusing a symlink in the cache path: ${dir}`);
  if (info && !info.isDirectory()) throw new Error(`the cache path is not a directory: ${dir}`);
  if (!info) {
    try {
      fs.mkdirSync(dir, { mode: 0o700 });
      fs.chmodSync(dir, 0o700);
    } catch (error) {
      if (error.code !== "EEXIST") throw error; // another start created it first
    }
    info = fs.lstatSync(dir);
    if (info.isSymbolicLink()) throw new Error(`refusing a symlink in the cache path: ${dir}`);
  }
  if (posix && uid !== undefined) {
    if (ownerOf(dir) !== uid) throw new Error(`the cache directory ${dir} is not owned by the current user`);
    // A directory we did not create is not repaired: others could have used the gap.
    if (fs.lstatSync(dir).mode & 0o022) throw new Error(`the cache directory ${dir} is group or world writable`);
  }
}

// The resolved cache root and every directory above it up to /: each belongs to
// the user or root, and no one else can write there (sticky is fine, as /tmp is).
// A refusal names the directory and points at NAB_MCP_BIN.
function checkChain(root, uid, ownerOf) {
  if (!posix || uid === undefined) return;
  for (let dir = root; ; dir = path.dirname(dir)) {
    const owner = ownerOf(dir);
    if (owner !== uid && owner !== 0) {
      throw new Error(`the cache path ${dir} is not owned by the current user or root; set NAB_MCP_BIN to a binary of your own`);
    }
    const mode = fs.statSync(dir).mode;
    if (mode & 0o022 && !(mode & 0o1000)) {
      throw new Error(`the cache path ${dir} is group or world writable; fix its mode or set NAB_MCP_BIN to a binary of your own`);
    }
    if (path.dirname(dir) === dir) break;
  }
}

const READ_CHUNK = 1024 * 1024;

// SHA-256 of a file on disk, read in bounded pieces.
function hashOf(file) {
  const hash = crypto.createHash("sha256");
  const buffer = Buffer.allocUnsafe(READ_CHUNK);
  const fd = fs.openSync(file, "r");
  try {
    for (;;) {
      const count = fs.readSync(fd, buffer, 0, buffer.length, null);
      if (count === 0) break;
      hash.update(buffer.subarray(0, count));
    }
  } finally {
    fs.closeSync(fd);
  }
  return hash.digest("hex");
}

// Writes the whole piece, whatever each write call takes. A call that takes
// nothing while bytes are pending is an I/O error, not a reason to try again.
function writeAll(fd, piece) {
  let rest = piece;
  while (rest.length > 0) {
    const written = fs.writeSync(fd, rest);
    if (written <= 0) throw new Error("a write to the cache file wrote no bytes (I/O error)");
    rest = rest.subarray(written);
  }
}

// Whether the file at `file` is a regular file, of a plausible size, that only
// this user can have changed (owned by them, one name, no group or other write
// bit) and whose bytes match `expected`. Anything else is a miss, and a miss
// deletes nothing: another start may be placing a good file there right now.
function verifiedCache(file, expected, maxBytes, uid, ownerOf) {
  const info = fs.lstatSync(file, { throwIfNoEntry: false });
  if (!info?.isFile() || info.size === 0 || info.size > maxBytes) return false;
  if (posix && (info.nlink !== 1 || info.mode & 0o022)) return false;
  if (posix && uid !== undefined && ownerOf(file) !== uid) return false;
  return hashOf(file) === expected;
}

const quietly = (action) => {
  try {
    action();
  } catch {
    // cleanup must never hide the real error
  }
};

// Removes temp files of ours (by name pattern only) that are older than
// `olderThanMs`: left by a start that was killed. A fresh one may be running.
function removeStaleTemps(dir, asset, olderThanMs) {
  const pattern = new RegExp(`^${asset.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\.[0-9a-f]+\\.tmp$`);
  for (const name of fs.readdirSync(dir)) {
    if (!pattern.test(name)) continue;
    const full = path.join(dir, name);
    const info = fs.lstatSync(full, { throwIfNoEntry: false });
    if (info?.isFile() && Date.now() - info.mtimeMs > olderThanMs) quietly(() => fs.rmSync(full, { force: true }));
  }
}

// The path of a binary whose bytes were hashed against the bundled checksum in
// this very call. Nothing runnable is left behind on any refusal.
async function ensureBinary({
  version, target, checksums, cacheRoot, get,
  uid = process.getuid?.(), ownerOf = (dir) => fs.lstatSync(dir).uid,
  tempSuffix = () => crypto.randomBytes(6).toString("hex"),
  hooks = {}, limits = {}, signal,
}) {
  const expected = expectedSha(checksums, target.asset);
  fs.mkdirSync(cacheRoot, { recursive: true, mode: 0o700 });
  const root = fs.realpathSync(cacheRoot); // every later path is built from the resolved root
  checkChain(root, uid, ownerOf);
  const nab = path.join(root, "nab");
  const versionDir = path.join(nab, version);
  privateDir(nab, uid, ownerOf);
  privateDir(versionDir, uid, ownerOf);
  const file = cacheFile(root, version, target);
  // A day: a suspended machine can hold a live temp file for minutes, never for a day.
  removeStaleTemps(versionDir, target.asset, 24 * 60 * 60 * 1000);
  const cap = limits.maxBytes ?? DEFAULT_MAX_BYTES;
  if (verifiedCache(file, expected, cap, uid, ownerOf)) {
    // Restore the execute bit only when it is missing: a read-only cache mount
    // holding a good binary still starts.
    if (posix && !(fs.statSync(file).mode & 0o100)) fs.chmodSync(file, 0o755);
    return file;
  }

  const temp = `${file}.${tempSuffix()}.tmp`;
  const fd = fs.openSync(temp, "wx", 0o600); // exclusive: never follows or reuses a name
  try {
    const url = `${RELEASES}/download/v${version}/${target.asset}`;
    await fetchBytes(url, { get, ...limits, signal }, (piece) => writeAll(fd, piece));
    fs.closeSync(fd);
  } catch (error) {
    quietly(() => fs.closeSync(fd));
    quietly(() => fs.rmSync(temp, { force: true }));
    throw error;
  }
  try {
    hooks.beforeVerify?.(temp);
    const actual = hashOf(temp); // what is on disk, not what was received
    if (actual !== expected) throw new Error(`checksum mismatch: expected ${expected}, got ${actual}`);
    fs.chmodSync(temp, 0o755);
    try {
      (hooks.renameFile ?? fs.renameSync)(temp, file);
    } catch (error) {
      // Another start (or, on Windows, a running copy) may hold the final path;
      // that file counts only if its own bytes verify, and a wrong one is cleared.
      if (!["EBUSY", "EPERM", "EEXIST", "EACCES"].includes(error.code)) throw error;
      if (!verifiedCache(file, expected, cap, uid, ownerOf)) {
        quietly(() => fs.rmSync(file, { force: true }));
        throw new Error(`checksum mismatch: the file at ${file} does not verify`);
      }
    }
    return file;
  } finally {
    quietly(() => fs.rmSync(temp, { force: true }));
  }
}

// ---- running -----------------------------------------------------------------

const SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"];

// NAB_MCP_BIN: the user's own binary, started as it is (no download, no hash).
function ownBinary(value) {
  if (!value) throw new Error("NAB_MCP_BIN is set but empty");
  if (!path.isAbsolute(value)) throw new Error(`NAB_MCP_BIN must be an absolute path, not ${value}`);
  const info = fs.statSync(value, { throwIfNoEntry: false });
  if (!info?.isFile()) throw new Error(`NAB_MCP_BIN does not name a file: ${value}`);
  if (posix) fs.accessSync(value, fs.constants.X_OK);
  return value;
}

function explain(error, version) {
  const manual = `Install nab another way (brew install nab, or cargo install nab, or a binary from ${RELEASES}/tag/v${version}) and set NAB_MCP_BIN to its absolute path.`;
  if (error.code === "UNSUPPORTED") return `${error.message}. ${manual}`;
  if (error.download) {
    return `${error.message}\nnab-mcp v${version} is downloaded once from github.com, which this machine must reach directly: Node does not use HTTPS_PROXY unless NODE_USE_ENV_PROXY=1 is set (Node 24). ${manual}`;
  }
  return error.message;
}

// Starts the verified binary and ends with its exit code. Signals are passed on
// to it; the launcher exits only after the child has.
async function run({
  argv, env, platform, arch, version, checksums, cacheRoot, get, spawn, exit, stderr, proc,
  limits, hooks, uid, ownerOf,
}) {
  let file;
  // Before a child exists a signal cancels the download; exit 128 + its number.
  const cancel = new AbortController();
  const NUMBERS = { SIGHUP: 1, SIGINT: 2, SIGTERM: 15 };
  const onSignal = SIGNALS.map((signal) => [signal, () => cancel.signal.aborted || cancel.abort(signal)]);
  for (const [signal, handler] of onSignal) proc.on(signal, handler);
  const stopListening = () => {
    for (const [signal, handler] of onSignal) proc.off(signal, handler);
  };
  try {
    if (env.NAB_MCP_BIN !== undefined) {
      file = ownBinary(env.NAB_MCP_BIN);
    } else {
      const target = targetFor(platform, arch);
      const home = env.HOME || env.USERPROFILE || os.homedir();
      const root = cacheRoot ?? defaultCacheRoot({ platform, env, home });
      const extra = {};
      if (uid !== undefined) extra.uid = uid;
      if (ownerOf !== undefined) extra.ownerOf = ownerOf;
      file = await ensureBinary({ version, target, checksums, cacheRoot: root, get, limits, hooks, signal: cancel.signal, ...extra });
    }
  } catch (error) {
    stopListening();
    if (cancel.signal.aborted) {
      exit(128 + NUMBERS[cancel.signal.reason]);
      return;
    }
    stderr(`${explain(error, version)}\n`);
    exit(1);
    return;
  }
  stopListening();
  if (cancel.signal.aborted) {
    exit(128 + NUMBERS[cancel.signal.reason]);
    return;
  }
  await new Promise((resolve) => {
    let child;
    try {
      child = spawn(file, argv, { stdio: "inherit" });
    } catch (error) {
      stderr(`could not start ${file}: ${error.message}\n`);
      exit(1);
      resolve();
      return;
    }
    // On Windows Node documents that only SIGKILL, SIGTERM, SIGINT and SIGQUIT
    // act (the child is then killed outright) and SIGHUP is ignored; kill() throws
    // only for a signal name the platform does not know, so it is guarded rather
    // than assumed (the throw could otherwise end the launcher before the child).
    const forwarders = SIGNALS.map((signal) => [
      signal,
      () => {
        try {
          child.kill(signal);
        } catch (error) {
          stderr(`could not pass ${signal} to the child: ${error.message}\n`);
        }
      },
    ]);
    for (const [signal, forward] of forwarders) proc.on(signal, forward);
    let finished = false;
    const finish = (code) => {
      if (finished) return;
      finished = true;
      for (const [signal, forward] of forwarders) proc.off(signal, forward);
      exit(code);
      resolve();
    };
    child.on("error", (error) => {
      stderr(`could not start ${file}: ${error.message}\n`);
      finish(1);
    });
    child.on("exit", (code) => finish(code ?? 1));
  });
}

module.exports = {
  targetFor, cacheFile, defaultCacheRoot, expectedSha, isAllowedUrl, fetchBytes, download, ensureBinary, run,
  DEFAULT_MAX_BYTES, DEFAULT_DEADLINE_MS, RELEASES, MAX_REDIRECTS,
};
