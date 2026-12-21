# This repository also serves as the inou/nrg Homebrew tap.
# Updated by the homebrew-pr job in .github/workflows/release.yml (scripts/bump-formula.py), which
# opens a PR after each stable release; review and merge it. To do it by hand, run
# scripts/bump-formula.py VERSION checksums.txt (musl archives are not used by this formula).
class Nrg < Formula
  desc "Rhai-scripted SSH deploys with optional health-gated rollouts"
  homepage "https://github.com/inou/nrgize-rs"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-aarch64-apple-darwin.tar.gz"
      sha256 "3e289b7dbd70704f708a5991b3d4b80997077ee688389d2e30dfb2ac288e6815"
    end
    on_intel do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-x86_64-apple-darwin.tar.gz"
      sha256 "17d4026aa983910e0b2df372c0465eab73959cbf3d366bba9868d2be62d2e688"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "f5b7c58f9ba597f67ebfa5b887350583628c67b66d1f24b1ea5ba4ceaf278515"
    end
    on_intel do
      url "https://github.com/inou/nrgize-rs/releases/download/v#{version}/nrg-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0a7de3fde69ee125f0f21e7f1f913fa1449d3fc87b559dd8d0667408b30577fb"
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
