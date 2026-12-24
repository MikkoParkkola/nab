# nab Claude Code Plugin

This plugin packages the nab MCP server with the research, URL insight, Wayback, Internet Archive, and O'Reilly skills that make nab useful as a one-click research-and-archive workflow.

nab is auth-aware fetch infrastructure, not a browser. It uses your existing browser sessions and local credentials to fetch clean markdown from public pages, internal SaaS, Google Workspace, paywalled research, and other URLs you are authorized to access.

## Install

Install the `nab` command line tool too, for the `/nab` command and the skills that call it (the MCP server needs no separate install):

```bash
brew tap MikkoParkkola/tap
brew install nab
# or: cargo install nab
```

Load the plugin from this repository:

```bash
claude --plugin-dir ./plugin
```

Or add this repository as a marketplace and install from it (needs Claude Code 2.1.275 or later):

```text
/plugin marketplace add MikkoParkkola/nab
/plugin install nab --marketplace MikkoParkkola/nab
```

The manifest carries no version: Claude Code versions the plugin by the commit it installs, so there is no number to keep in step with `Cargo.toml`. A new commit reaches you when you update the plugin (`claude plugin update nab@nab`) or turn on auto-update for this marketplace.

Validate the package:

```bash
claude plugin validate ./plugin
python3 scripts/validate_nab_plugin.py
```

The MCP server needs no separate install. `plugin/.mcp.json` (the only MCP config here) starts it with `npx`, so you need Node 18 or later. The launcher package `@mikkoparkkola/nab`, pinned to one exact version from npm's own registry, downloads itself the matching `nab-mcp` release binary on first start, checks its SHA-256 against a list inside the package, and keeps it in your cache. The first start needs npm and GitHub reachable once; later starts need neither. For a host without a released binary, or a build of your own, set `NAB_MCP_BIN` to the absolute path of your `nab-mcp` and the launcher runs that file instead.

Tested on 2026-12-24 with Claude Code 2.1.358: on macOS (Apple silicon) and on native Windows (Windows Server 2025), `claude mcp list` shows the `nab` server as connected from a fresh home and npm cache, and the server answers `initialize` and `tools/list`. Other Claude Code versions on Windows are untested; the command is `npx`, which is `npx.cmd` there.

## Command

Use the `/nab` command shape for the workflow:

```text
/nab fetch <url>
/nab fetch --cookies brave <url>
/nab archive <url>
/nab research <topic>
```

Claude Code may namespace plugin commands as `/nab:nab`; the command keeps the same arguments.

## Auth Path

nab distinguishes itself from curl-style fetchers by reusing real local auth:

- `--cookies brave` loads cookies from Brave for pages where you are already signed in.
- Browser cookie injection also supports Chrome, Firefox, Safari, Edge, and Dia from the nab CLI.
- `--1password` uses the 1Password CLI path for login, including TOTP/MFA where nab can automate it.
- WebAuthn/passkey and anti-bot handling stay in nab itself; the plugin only packages the workflow.

The fetch-time YARA-X guard remains active by default in nab. The `nab-yara-edge` hook included here is a WARN stub for MIK-3390 and does not replace nab's built-in scanning.

## Worked Examples

### Authenticated Fetch

```text
/nab fetch --cookies brave https://docs.google.com/document/d/DOCID/edit
```

Expected flow: use nab MCP fetch when available, otherwise run `nab fetch --cookies brave <url>`. Return clean markdown from the authenticated page and note whether the MCP or CLI path was used.

### Archived Snapshot Retrieval

```text
/nab archive https://example.com/research/post
```

Expected flow: use the bundled Wayback skill to save or find a snapshot, fetch the archived URL through nab, then return the snapshot URL plus extracted markdown evidence.

### Multi-Source Research

```text
/nab research "state of MCP plugin distribution for auth-aware web research"
```

Expected flow: combine the bundled `research`, `url-insight`, `wayback`, `ia`, and `oreilly` skills. Fetch URLs with nab, lock durable evidence in Wayback where useful, consult Internet Archive metadata when relevant, and use O'Reilly for practitioner material.

## Bundled Components

- `commands/nab.md` - `/nab` fetch/archive/research command prompt
- `skills/research` - general research routing
- `skills/url-insight` - URL triage and ROI scoring
- `skills/wayback` - Wayback Machine and CDX workflows
- `skills/ia` - Internet Archive item workflows
- `skills/oreilly` - O'Reilly practitioner search
- `.mcp.json` - auto-registers `nab-mcp`
- `hooks/nab-yara-edge.sh` - non-blocking YARA-X edge warning stub

## Rollback

Installed from the marketplace: `claude plugin uninstall nab@nab`. Loaded from a checkout: stop passing `--plugin-dir ./plugin`. The nab binary, nab MCP server, and upstream Claude Elite skills remain unaffected.
