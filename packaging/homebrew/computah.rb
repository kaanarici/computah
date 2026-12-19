# After release, run from the repo root: node packaging/homebrew/fill-checksums.mjs
class Computah < Formula
  desc "Background-first native computer use driver for desktop apps"
  homepage "https://github.com/kaanarici/computah"
  version "0.1.7"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-arm64.tar.gz"
      sha256 "REPLACE_SHA256"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-x64.tar.gz"
      sha256 "REPLACE_SHA256"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-arm64.tar.gz"
      sha256 "REPLACE_SHA256"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-x64.tar.gz"
      sha256 "REPLACE_SHA256"
    end
  end

  def install
    bin.install "computah"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/computah --version")
  end
end
