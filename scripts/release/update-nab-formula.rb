#!/usr/bin/env ruby
# frozen_string_literal: true

# Rewrite the four URL + sha256 pairs of the nab tap formula for a release.
#   usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS
# CHECKSUMS is the release's checksums-sha256.txt ("<hex>  <asset>" lines).
# Nothing is written unless every platform is updated, so a failure never
# leaves a half-bumped formula behind.

formula, version, checksums = ARGV
abort "usage: update-nab-formula.rb FORMULA VERSION CHECKSUMS" unless formula && version && checksums
abort "formula not found: #{formula}" unless File.file?(formula)
abort "checksums not found: #{checksums}" unless File.file?(checksums)

assets = %w[
  nab-aarch64-apple-darwin
  nab-x86_64-apple-darwin
  nab-aarch64-unknown-linux-gnu
  nab-x86_64-unknown-linux-gnu
]

sums = File.readlines(checksums, chomp: true).to_h { |l| l.split(/\s+/, 2).reverse }
content = File.read(formula)

assets.each do |asset|
  sha = sums[asset]
  abort "missing checksum for #{asset}" unless sha&.match?(/\A\h{64}\z/)

  block = %r{url "https://github\.com/MikkoParkkola/nab/releases/download/v[^/"]+/#{asset}"\n(\s+)sha256 "\h{64}"}
  new_block = %(url "https://github.com/MikkoParkkola/nab/releases/download/v#{version}/#{asset}"\n\\1sha256 "#{sha.downcase}")
  abort "no #{asset} block in #{formula}" unless content.gsub!(block, new_block)
end

File.write(formula, content)
