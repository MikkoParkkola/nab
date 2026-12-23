# Security Policy

## Supported Versions

Only the latest release is supported. nab is before 1.0 and has one line of releases: a fix ships in a new release, not as a patch to an older one.

| Version | Supported |
|---------|-----------|
| The latest release | :white_check_mark: |
| Anything older | :x: |

## Fix-time targets

These are targets, not promises. They count from the day we confirm a report.

| Severity | Target for a released fix |
|----------|---------------------------|
| Critical (including a vulnerability being actively exploited) | 7 days |
| High | 30 days |
| Medium | 90 days |

## Reporting a Vulnerability

If you discover a security vulnerability in nab, please report it responsibly.

**Do NOT open a public GitHub issue for security vulnerabilities.**

Instead, please email **mikko.parkkola@iki.fi** with:

1. A description of the vulnerability
2. Steps to reproduce
3. Impact assessment
4. Any suggested fix (optional)

You will receive an acknowledgment within 48 hours and a detailed response within 7 days.

## Security Scope

nab handles sensitive data including:

- **Browser cookies**: Extracted from local browser databases (Brave, Chrome, Firefox, Safari, Edge)
- **1Password credentials**: Retrieved via the 1Password CLI (`op`)
- **TLS connections**: HTTP/2, HTTP/3 (QUIC), TLS 1.3
- **Authentication tokens**: Session cookies, OAuth tokens, CSRF tokens

### Security Measures

- **Local processing**: Page content, cookies, and credentials stay on this machine. A fetch goes to the URL you asked for.
- **Daily heartbeat**: A release build sends at most one POST per day to `https://telemetry.revaluator.ai/v1/heartbeat`. The body is `project`, `event`, `version`, `runtime`, `install_id`, `install_date`, and `machine_id`. It has no hostname, no username, no cookie, and no fetched URL. Debug builds, tests, CI, and runs launched by Cargo do not send it. The command waits for that post on the way out, up to three seconds, and only on a day when a send is due. Set `NAB_NO_TELEMETRY`, `NO_TELEMETRY`, or `DO_NOT_TRACK` to a value other than `0` or `false` to turn it off.
- **SSRF protection**: URL validation rejects private/internal IP ranges by default.
- **Cookie isolation**: Browser cookie databases are read-only; nab never writes to them.
- **Session isolation**: Named MCP sessions use independent cookie jars.
- **TLS verification**: Certificate validation is always enabled (no `--insecure` flag).
- **Dependency auditing**: `cargo audit` runs in CI on every push with a bounded timeout.

## Disclosure Policy

We follow coordinated disclosure:

1. Reporter submits vulnerability privately
2. We confirm and assess within 7 days
3. We develop and test a fix
4. We release the fix and publish a security advisory
5. Reporter is credited (unless they prefer anonymity)
