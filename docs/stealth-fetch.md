# Fetching with the browser-handshake client: `nab fetch --stealth`

For sites you are authorised to read: your own, a partner's, or one whose owner has said so. This is authorised use only. It makes no promise of getting past any site's checks, and nothing here helps with a site that has not agreed to be read.

## What it does

`nab fetch --stealth URL` sends one GET to `URL` through the client that presents a Chrome 137 TLS handshake and Chrome's headers (the client `nab linkedin` uses), instead of nab's ordinary client. Only for a host you have listed. Without the flag nothing changes.

```bash
export NAB_STEALTH_ALLOWLIST="partner.example,docs.example.org"
nab fetch --stealth https://www.partner.example/page
```

## The list

`NAB_STEALTH_ALLOWLIST` is a comma separated list of host names. A host matches an entry when it equals it or sits below it (`www.partner.example` for `partner.example`; `evil-partner.example` does not match). It is read from the environment only: not from a project file, not from a page nab fetched. An entry with a scheme, port, path or space is skipped, and so is an entry with no dot (`com`, `test`): a typo must not list a whole suffix. With no list, every host is refused, `linkedin.com` included (the LinkedIn commands keep their own built-in domain).

## What it refuses, before any request

A host that is not on the list; an http URL; user info in the URL; a proxy, Tor or a proxy variable (the client connects directly); a method other than GET (written `GET`, in capitals); `--headers` and `--capture-cookies` (this route returns no response headers or cookies); `-o` (the page goes to stdout); `--render`, `--render-dom`, `--interactive`, `--batch` and `--warmup-url`; options this route does not apply and so refuses instead of dropping: `--data`, `--add-header`, `--1password`, `--auto-referer`, `--raw-html`, `--links`, `--focus`, `--diff`, `--max-output-tokens`, `--detect-labyrinth`; a build without the `impersonate` feature. The existing address policy (no private addresses unless you allow them) is applied to the first URL before the request, and the request then connects to the address it approved, with the certificate checked for the host name. Browser cookies are looked up only after all of this has passed.

## Redirects

None is followed. A 3xx answer ends the command with a message naming the status and the target's scheme, host and port (never the path or query). If that address is on your list, run the command again with it.

## Limits

The response carries no headers, so relative links resolve against the URL you asked for. The `--cookies` header for the first URL is sent as it is for the LinkedIn commands. Every 3xx answer is reported, not followed.

## What the screening found

Before this was built, nab's plain fetch was read once against eight sites that had refused it in the past or are known for bot checks (2026-12-20, one request each, no cookies). Five returned their real content with the ordinary client; one returned a status only; two returned thin pages, and no comparison with a Chrome-handshake client was run on them. No site in the screening needed `--stealth`. See `docs/anti-bot-strategy.md` for the rest of the ladder (cookies, `--render`, site readers).
