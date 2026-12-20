# After release, run from the repo root: node packaging/homebrew/fill-checksums.mjs
class Computah < Formula
  desc "Background-first native computer use driver for desktop apps"
  homepage "https://github.com/kaanarici/computah"
  version "0.1.9"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-arm64.tar.gz"
      sha256 "671ac9bf75932dd627dd4344341536761e4df6d51c8a3795a2cad8fd27678de0"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-x64.tar.gz"
      sha256 "431753f6c280100b3e51c806b3f09263b2f5ed1cb4cc6333abdd7e1770899c9d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-arm64.tar.gz"
      sha256 "6dd6188ceccbd435868052148f915f5ecf734dad117161d6497ab120eac3b766"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-x64.tar.gz"
      sha256 "fa13b14dd01402b8c2be94510e924a39218314e7fb9e0c09c371cb55e238b8e6"
    end
  end

  def install
    bin.install "computah"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/computah --version")
  end
end
