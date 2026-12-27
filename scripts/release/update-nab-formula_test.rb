# frozen_string_literal: true
# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

# Tests for update-nab-formula.rb (MIK-11334). Stdlib only:
#   ruby scripts/release/update-nab-formula_test.rb
require "minitest/autorun"
require "open3"
require "tmpdir"

class UpdateNabFormulaTest < Minitest::Test
  DIR = __dir__
  SCRIPT = File.join(DIR, "update-nab-formula.rb")
  GOOD_SUMS = File.join(DIR, "fixtures", "checksums-0.14.0.txt")
  SHAS = {
    "nab-aarch64-apple-darwin" => "509a1de4ee75eced13bf3ce68a2c4ecdfbcb693da74e363b2d750a73157dfed9",
    "nab-x86_64-apple-darwin" => "62bdd7b602719b8b8e7e636f677d172e43030b0857b2a0891eb1cc5152bb94eb",
    "nab-aarch64-unknown-linux-gnu" => "2cb4d8093e32174e69f889e8684609a2ceb4e2c5385a6bbb206cbb4a793bf722",
    "nab-x86_64-unknown-linux-gnu" => "a59839bb256f94095b88d5028c6d2923683d07ffebe40a96f27162ec77cfeeaf"
  }.freeze

  def setup
    @dir = Dir.mktmpdir
    @formula = File.join(@dir, "nab.rb")
    FileUtils.cp(File.join(DIR, "fixtures", "nab-old.rb"), @formula)
  end

  def teardown
    FileUtils.remove_entry(@dir)
  end

  def run_script(version, sums = GOOD_SUMS)
    Open3.capture3("ruby", SCRIPT, @formula, version, sums)
  end

  def sums_file(text)
    path = File.join(@dir, "sums.txt")
    File.write(path, text)
    path
  end

  def assert_refused(version, sums, message)
    before = File.read(@formula)
    _out, err, status = run_script(version, sums)
    refute status.success?, "expected failure"
    assert_includes err, message
    assert_equal before, File.read(@formula), "formula must stay untouched"
  end

  def test_rewrites_all_four_platforms
    _out, err, status = run_script("0.14.0")
    assert status.success?, err
    text = File.read(@formula)
    refute_includes text, "v0.1.0"
    SHAS.each do |asset, sha|
      assert_includes text, "v0.14.0/#{asset}\"\n      sha256 \"#{sha}\""
    end
    assert_equal 4, text.scan("/download/v0.14.0/nab-").size
    refute(Dir.children(@dir).any? { |f| f.include?(".tmp") }, "temp file left behind")
  end

  def test_missing_checksum_fails
    assert_refused("0.14.0", sums_file("#{SHAS['nab-aarch64-apple-darwin']}  nab-aarch64-apple-darwin\n"),
                   "missing checksum for nab-x86_64-apple-darwin")
  end

  def test_malformed_digest_on_last_platform_fails
    lines = SHAS.map { |asset, sha| "#{asset == 'nab-x86_64-unknown-linux-gnu' ? sha[0, 63] : sha}  #{asset}" }
    assert_refused("0.14.0", sums_file(lines.join("\n") + "\n"), "malformed checksum line 4")
  end

  def test_blank_line_fails
    lines = SHAS.map { |asset, sha| "#{sha}  #{asset}" }
    assert_refused("0.14.0", sums_file(lines.join("\n\n") + "\n"), "malformed checksum line 2")
  end

  def test_duplicate_asset_fails
    sha = SHAS["nab-aarch64-apple-darwin"]
    assert_refused("0.14.0", sums_file("#{sha}  nab-x86_64-apple-darwin\n#{sha}  nab-x86_64-apple-darwin\n"),
                   "duplicate checksum for nab-x86_64-apple-darwin")
  end

  def test_formula_missing_the_final_platform_block_fails_and_keeps_bytes
    text = File.read(@formula)
    cut = text.index(/^\s*on_intel do\n\s*url ".*x86_64-unknown-linux-gnu/)
    File.write(@formula, text[0...cut] + "  end\nend\n")
    assert_refused("0.14.0", GOOD_SUMS, "no nab-x86_64-unknown-linux-gnu block")
    refute(Dir.children(@dir).any? { |f| f.include?(".tmp") }, "temp file left behind")
  end

  def test_prerelease_tag_notices_and_changes_nothing
    %w[0.15.0-alpha2 0.15.0-rc.10 0.15.0+build5].each do |v|
      before = File.read(@formula)
      out, err, status = run_script(v)
      assert status.success?, err
      assert_includes out, "::notice::#{v}"
      assert_equal before, File.read(@formula)
    end
  end

  def test_garbage_version_fails
    assert_refused("v0.14", GOOD_SUMS, "invalid version: v0.14")
  end

  def test_older_plain_release_is_refused
    File.write(@formula, File.read(@formula).sub("v0.1.0/nab-aarch64-apple-darwin", "v0.14.10/nab-aarch64-apple-darwin"))
    assert_refused("0.14.9", GOOD_SUMS, "refusing to downgrade to v0.14.9")
  end

  def test_refuses_downgrade
    File.write(@formula, File.read(@formula).sub("v0.1.0/nab-aarch64-apple-darwin", "v0.15.0/nab-aarch64-apple-darwin"))
    assert_refused("0.14.0", GOOD_SUMS, "refusing to downgrade to v0.14.0")
  end

  def test_rerun_for_same_version_is_a_no_op
    assert run_script("0.14.0")[2].success?
    once = File.read(@formula)
    assert run_script("0.14.0")[2].success?
    assert_equal once, File.read(@formula)
  end

  def test_stray_url_at_another_version_fails
    stray = "\n  # mirror: https://github.com/MikkoParkkola/nab/releases/download/v0.0.9/nab-extra\n"
    File.write(@formula, File.read(@formula).sub(/\nend\n\z/, "#{stray}end\n"))
    assert_refused("0.14.0", GOOD_SUMS, "download URL still at another version: v0.0.9")
  end
end
