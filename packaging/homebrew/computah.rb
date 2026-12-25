# After release, run from the repo root: node packaging/homebrew/fill-checksums.mjs
class Computah < Formula
  desc "Background-first native computer use driver for desktop apps"
  homepage "https://github.com/kaanarici/computah"
  version "0.1.10"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-arm64.tar.gz"
      sha256 "06c63a4a8bdc7111b97abb0ad9033802e468f5e111377514800461474a9327f9"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-x64.tar.gz"
      sha256 "354ef239f07c802ec8ba38d6319fa3ede228fce282407ddb8f545ed404913afc"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-arm64.tar.gz"
      sha256 "2d25e7deb67c418eaa0bef91306f8787b9765170601d1fe2cda27a3309a26e2a"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-x64.tar.gz"
      sha256 "39c4c018a045f8025310d862a373e5c2561954f39f19ae52ce3f18b2ec09fb6e"
    end
  end

  def install
    bin.install "computah"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/computah --version")
  end
end
