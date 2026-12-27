#!/usr/bin/env ruby
# frozen_string_literal: true
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Rewrite the four URL + sha256 pairs of the nab tap formula for a release.
#   usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS
# CHECKSUMS is the release's checksums-sha256.txt ("<64 hex>  <asset>" lines).
# The formula is replaced atomically and only when every platform updated, so
# a failure never leaves a half-bumped or truncated formula behind.

formula, version, checksums = ARGV
abort "usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS" unless formula && version && checksums
abort "formula not found: #{formula}" unless File.file?(formula)
abort "checksums not found: #{checksums}" unless File.file?(checksums)
triple = ->(v) { v.match(/\A(\d+)\.(\d+)\.(\d+)\z/)&.captures&.map(&:to_i) }

# Only plain X.Y.Z releases go into the stable formula; a prerelease or build
# tag is skipped on purpose, with exit 0.
unless triple.(version)
  abort "invalid version: #{version}" unless version.match?(/\A\d+\.\d+\.\d+[-+]\S+\z/)

  puts "::notice::#{version} is not a plain release, so the stable tap formula keeps its version."
  exit 0
end

assets = %w[
  nab-aarch64-apple-darwin
  nab-x86_64-apple-darwin
  nab-aarch64-unknown-linux-gnu
  nab-x86_64-unknown-linux-gnu
]

sums = {}
File.readlines(checksums, chomp: true).each_with_index do |line, i|
  m = line.match(/\A(\h{64})  (\S+)\z/) or abort "malformed checksum line #{i + 1}: #{line.inspect}"
  abort "duplicate checksum for #{m[2]}" if sums.key?(m[2])
  sums[m[2]] = m[1].downcase
end

content = File.read(formula)

# A retried or delayed job for an older tag must not overwrite a newer formula.
url_re = %r{releases/download/v([^/"]+)/}
content.scan(url_re).flatten.each do |v|
  t = triple.(v)
  next unless t && (t <=> triple.(version)) == 1

  abort "formula already at newer version v#{v}; refusing to downgrade to v#{version}"
end

assets.each do |asset|
  sha = sums[asset] or abort "missing checksum for #{asset}"

  block = %r{url "https://github\.com/MikkoParkkola/nab/releases/download/v[^/"]+/#{asset}"\n(\s+)sha256 "\h{64}"}
  new_block = %(url "https://github.com/MikkoParkkola/nab/releases/download/v#{version}/#{asset}"\n\\1sha256 "#{sha}")
  abort "no #{asset} block in #{formula}" unless content.gsub!(block, new_block)
end

stale = content.scan(url_re).flatten.reject { |v| v == version }
abort "download URL still at another version: v#{stale.first}" unless stale.empty?

tmp = "#{formula}.tmp#{Process.pid}"
begin
  File.open(tmp, File::WRONLY | File::CREAT | File::EXCL, 0o644) { |f| f.write(content) }
  File.rename(tmp, formula)
rescue StandardError
  File.delete(tmp) if File.exist?(tmp)
  raise
end
