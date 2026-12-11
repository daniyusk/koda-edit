class KodaTui < Formula
  desc "Lightweight native terminal code editor (TUI) for koda-edit"
  homepage "https://github.com/koda-edit/koda-edit"
  version "0.1.0"
  license "MPL-2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/koda-edit/koda-edit/releases/download/v0.1.0/koda-tui-0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_ARM64_SHA256"
    else
      url "https://github.com/koda-edit/koda-edit/releases/download/v0.1.0/koda-tui-0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_X64_SHA256"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/koda-edit/koda-edit/releases/download/v0.1.0/koda-tui-0.1.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_ARM64_SHA256"
    else
      url "https://github.com/koda-edit/koda-edit/releases/download/v0.1.0/koda-tui-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_X64_SHA256"
    end
  end

  def install
    bin.install "koda-tui"
    (share/"koda/extensions").install Dir["extensions/*"] if Dir.exist?("extensions")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/koda-tui --version")
  end
end
