# Homebrew formula for nitro. Lives in a tap (e.g. AnayGarodia/homebrew-nitro)
# until/unless it graduates to homebrew-core. The release workflow's tarballs
# are the upstream; fill VERSION and the three sha256s per release (the
# publish checklist's stamp step does this mechanically).
class Nitro < Formula
  desc "Beastly fast tests for AI coding agents"
  homepage "https://github.com/AnayGarodia/nitro"
  version "REPLACE_VERSION" # e.g. 0.1.0

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/AnayGarodia/nitro/releases/download/v#{version}/nitro-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_SHA256_DARWIN_ARM64"
    else
      url "https://github.com/AnayGarodia/nitro/releases/download/v#{version}/nitro-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_SHA256_DARWIN_X64"
    end
  end

  on_linux do
    url "https://github.com/AnayGarodia/nitro/releases/download/v#{version}/nitro-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
    sha256 "REPLACE_SHA256_LINUX_X64"
  end

  def install
    bin.install "nitro", "nitrod"
  end

  test do
    assert_match "nitro", shell_output("#{bin}/nitro --help")
  end
end
