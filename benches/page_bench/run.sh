#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Score nab's page reader and the classic one next to two others.
#   benches/page_bench/run.sh          all 1,497 practice pages
#   benches/page_bench/run.sh dev 30   every 30th of them, for a quick look
# `test` instead of `dev` is for one run of finished work: never tune on it.
set -eu
cd "$(dirname "$0")/../.."
data=target/page_bench
pages=c039d5ee9f5a3a984a0e167e63aacd04e76e78a9
# A restored build cache can hold the folder without a whole repository.
if ! git -C "$data" checkout -q "$pages" 2>/dev/null; then
    rm -rf "$data"
    git clone -q https://github.com/Murrough-Foley/web-content-extraction-benchmark "$data"
    git -C "$data" checkout -q "$pages"
fi
cargo build --release --example page_bench
exec uv run --no-project --python 3.13 --with trafilatura==2.4.0 --with rs-trafilatura==0.1.1 \
    python benches/page_bench/score.py "$data" "${1:-dev}" "${2:-1}" target/release/examples/page_bench
