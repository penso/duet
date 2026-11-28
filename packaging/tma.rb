# Homebrew formula template for tma.
#
# Not published yet: once a release exists, copy this into a tap (for
# example github.com/penso/homebrew-tap as Formula/tma.rb), replace VERSION
# and each sha256 with the values from the release's SHA256SUMS, then
#   brew install penso/tap/tma
# `packaging/README.md` has the steps.
class Tma < Formula
  desc "Share a live agent session with humans and other agents"
  homepage "https://github.com/penso/tma"
  version "VERSION"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/penso/tma/releases/download/v#{version}/tma-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "SHA256_AARCH64_APPLE_DARWIN"
    end
    on_intel do
      url "https://github.com/penso/tma/releases/download/v#{version}/tma-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "SHA256_X86_64_APPLE_DARWIN"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/penso/tma/releases/download/v#{version}/tma-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "SHA256_AARCH64_UNKNOWN_LINUX_GNU"
    end
    on_intel do
      url "https://github.com/penso/tma/releases/download/v#{version}/tma-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "SHA256_X86_64_UNKNOWN_LINUX_GNU"
    end
  end

  def install
    bin.install "tma"
  end

  def caveats
    <<~EOS
      Register tma in your agents (Claude Code, Codex, Gemini CLI, opencode):
        tma install
      Then check everything with:
        tma doctor
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tma --version")
  end
end
