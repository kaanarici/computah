# After release, run from the repo root: node packaging/homebrew/fill-checksums.mjs
class Computah < Formula
  desc "Background-first native computer use driver for desktop apps"
  homepage "https://github.com/kaanarici/computah"
  version "0.1.8"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-arm64.tar.gz"
      sha256 "e8a89225f64bc68beb548ebbf94a4e8b5088c8e6d745afa75b1f3d1f49bf5189"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-darwin-x64.tar.gz"
      sha256 "04e55ad6edbfa347ed65fab067c3f9296192ce4c4e2487c4a48153216924bb37"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-arm64.tar.gz"
      sha256 "d3565d5a929771d4ac4b88a8366a04e2f221a330360b3f6ca1880b886ae8ff81"
    end

    on_intel do
      url "https://github.com/kaanarici/computah/releases/download/v#{version}/computah-linux-x64.tar.gz"
      sha256 "dcc6221c80cf4ac788d690c2e52c69d4ca1608b3a1a25227eb32d30233e997a3"
    end
  end

  def install
    bin.install "computah"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/computah --version")
  end
end
