#!/usr/bin/env ruby
# frozen_string_literal: true

# Rewrite the four URL + sha256 pairs of the nab tap formula for a release.
#   usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS
# CHECKSUMS is the release's checksums-sha256.txt ("<64 hex>  <asset>" lines).
# The formula is replaced atomically and only when every platform updated, so
# a failure never leaves a half-bumped or truncated formula behind.

formula, version, checksums = ARGV
abort "usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS" unless formula && version && checksums
abort "formula not found: #{formula}" unless File.file?(formula)
abort "checksums not found: #{checksums}" unless File.file?(checksums)
abort "invalid version: #{version}" unless Gem::Version.correct?(version)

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
  next unless Gem::Version.correct?(v) && Gem::Version.new(v) > Gem::Version.new(version)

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
File.write(tmp, content)
File.rename(tmp, formula)
