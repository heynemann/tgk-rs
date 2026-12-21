#!/usr/bin/env bash
# Render the Homebrew formula for one tgk release from its sha256.sum.
# Usage: homebrew-formula.sh VERSION SHA256SUM_FILE > Formula/tgk.rb
set -euo pipefail

version=$1
sums=$2
base="https://github.com/heynemann/tgk-rs/releases/download/v${version}"

checksum() {
  local file="tgk-$1.tar.xz" hash
  hash=$(awk -v f="*${file}" '$2 == f { print $1 }' "$sums")
  if [[ -z $hash ]]; then
    echo "no checksum for ${file} in ${sums}" >&2
    return 1
  fi
  printf '%s' "$hash"
}

mac_arm=$(checksum aarch64-apple-darwin)
mac_intel=$(checksum x86_64-apple-darwin)
linux_arm=$(checksum aarch64-unknown-linux-musl)
linux_intel=$(checksum x86_64-unknown-linux-musl)

cat <<EOF
class Tgk < Formula
  desc "Test gatekeeper: limit concurrent test runs per group"
  homepage "https://github.com/heynemann/tgk-rs"
  license "MIT"

  on_macos do
    on_arm do
      url "${base}/tgk-aarch64-apple-darwin.tar.xz"
      sha256 "${mac_arm}"
    end
    on_intel do
      url "${base}/tgk-x86_64-apple-darwin.tar.xz"
      sha256 "${mac_intel}"
    end
  end

  on_linux do
    on_arm do
      url "${base}/tgk-aarch64-unknown-linux-musl.tar.xz"
      sha256 "${linux_arm}"
    end
    on_intel do
      url "${base}/tgk-x86_64-unknown-linux-musl.tar.xz"
      sha256 "${linux_intel}"
    end
  end

  def install
    bin.install "tgk"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tgk --version")
  end
end
EOF
