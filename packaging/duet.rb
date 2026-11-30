# Homebrew formula template for duet.
#
# Not published yet: once a release exists, copy this into a tap (for
# example github.com/penso/homebrew-tap as Formula/duet.rb), replace VERSION
# and each sha256 with the values from the release's SHA256SUMS, then
#   brew install penso/tap/duet
# `packaging/README.md` has the steps.
class Duet < Formula
  desc "Pair programming for agents — across teammates, machines, and harnesses"
  homepage "https://github.com/penso/duet"
  version "VERSION"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/penso/duet/releases/download/v#{version}/duet-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "SHA256_AARCH64_APPLE_DARWIN"
    end
    on_intel do
      url "https://github.com/penso/duet/releases/download/v#{version}/duet-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "SHA256_X86_64_APPLE_DARWIN"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/penso/duet/releases/download/v#{version}/duet-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "SHA256_AARCH64_UNKNOWN_LINUX_GNU"
    end
    on_intel do
      url "https://github.com/penso/duet/releases/download/v#{version}/duet-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "SHA256_X86_64_UNKNOWN_LINUX_GNU"
    end
  end

  def install
    bin.install "duet"
  end

  def caveats
    <<~EOS
      Register duet in your agents (Claude Code, Codex, Gemini CLI, opencode):
        duet install
      Then check everything with:
        duet doctor
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/duet --version")
  end
end
