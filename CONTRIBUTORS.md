# Contributors

nab is built with help from people outside the project. Thank you to everyone who reports bugs, sends fixes and tells us when something we depend on changes.

## External contributors

- **@zyl71**
  - [#425](https://github.com/MikkoParkkola/nab/commit/2467aafe) — removed stale security-advisory ignore entries from the dependency audit configuration, ignores that muted nothing and would have hidden a regression (the last one went in #432)

- **@kennx**
  - [#36](https://github.com/MikkoParkkola/nab/issues/36) — reported that `nab fetch` looked for the browser cookie database in a macOS path on Linux; fixed by using each platform's own cookie store paths

- **@0x676e67**
  - [#59](https://github.com/MikkoParkkola/nab/issues/59) — author of the `rquest` HTTP client; told us it was renamed to `wreq` and that the 5.x API was unchanged, which led to the migration in #60
