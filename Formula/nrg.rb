# This repository also serves as the inou/nrg Homebrew tap.
# Updated by the homebrew-pr job in .github/workflows/release.yml (scripts/bump-formula.py), which
# opens a PR after each stable release; review and merge it. To do it by hand, run
# scripts/bump-formula.py VERSION checksums.txt (musl archives are not used by this formula).
class Nrg < Formula
  desc "Rhai-scripted SSH deploys with optional health-gated rollouts"
  homepage "https://github.com/inou/nrgize-rs"
  version "0.4.1"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-aarch64-apple-darwin.tar.gz"
      sha256 "60927355c3015f8c08872878b074ef889b05961c0256e3a21421ba72b83ff8cb"
    end
    on_intel do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-x86_64-apple-darwin.tar.gz"
      sha256 "978bf4b58318026db86b09b8367bf13b9f3664f5020aa4564b0b4a700855458e"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a36dbb79a1c22e81f5f19979e31f400409e7f5754ccc77307d30cc941c051884"
    end
    on_intel do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "05b725b7c9b659823fa902d11db24ec57df8e1a3cd0e0cbb9318b36125e86699"
    end
  end

  # Each release asset is a single-file archive (see .github/workflows/release.yml's Package
  # step) — the `nrg` binary sits at the archive root, no wrapping directory.
  def install
    bin.install "nrg"
  end

  test do
    assert_equal "nrg #{version}", shell_output("#{bin}/nrg --version").strip
    system "#{bin}/nrg", "--help"
  end
end
