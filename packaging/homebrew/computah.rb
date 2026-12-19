# After release, run from the repo root: node packaging/homebrew/fill-checksums.mjs
class Computah < Formula
  desc "Background-first native computer use driver for desktop apps"
  homepage "https://github.com/kaanarici/computah"
  version "0.1.7"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-arm64.tar.gz"
      sha256 "506bcd2ec493ed91ee955981293cbee1272f0c23bec240afe0d671b3ff95e30b"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-x64.tar.gz"
      sha256 "e62f85d5b29be339f6d3958c18a20da2602e764c0b7343e2c2ff31583f270668"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-arm64.tar.gz"
      sha256 "ea69ea29faff80d4cc01b46fa2c014bf350ee0d4587828db6a77ecc378d9df38"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-x64.tar.gz"
      sha256 "368b27f02428bf9ef61bdc071be973e85d21dd64120df700a9bd95acf44c1f1b"
    end
  end

  def install
    bin.install "computah"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/computah --version")
  end
end
