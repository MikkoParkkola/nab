# MCP 2026-07-28 schema (vendored test data)

`schema.json` is `schema/2026-07-28/schema.json` from
https://github.com/modelcontextprotocol/modelcontextprotocol at commit
`271ecc9accafdd9b83a3c869fa67c22953b2af80`, byte for byte.
SHA-256: `ef70b61f99b6d2e5e3b46863822eab08dff6a45bedc7a08914e0e5b133f40203`.

The `mcp_2026` tests validate server replies against it. It is vendored so
the test run makes no request for it (MIK-11477); `tests/mcp2026/check.rs`
compares the file with this hash before it uses it.

`LICENSE` is the licence file of that commit. The project licenses
specification contributions under Apache-2.0 (contributions not yet
relicensed stay under MIT). The folder is test data only: it sits under
`tests/`, which `Cargo.toml` excludes from the published crate.
