# Template Homebrew formula for the external tap (monstercameron/homebrew-tap).
# Replace each REPLACE_WITH_SHA256_* placeholder with the matching digest from
# the release's verified SHA256SUMS asset before publishing to the tap.
#
# Note: macOS release tarballs are currently unsigned and not notarized.
class Execute < Formula
  desc "Readable Unix workflows with declarative applets and direct pipes"
  homepage "https://github.com/monstercameron/NextGenScriptingLanguage"
  version "0.9.0-rc.5"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/monstercameron/NextGenScriptingLanguage/releases/download/v#{version}/execute-#{version}-macos-arm64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_MACOS_ARM64"
    else
      url "https://github.com/monstercameron/NextGenScriptingLanguage/releases/download/v#{version}/execute-#{version}-macos-x64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_MACOS_X64"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/monstercameron/NextGenScriptingLanguage/releases/download/v#{version}/execute-#{version}-linux-arm64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_LINUX_ARM64"
    else
      url "https://github.com/monstercameron/NextGenScriptingLanguage/releases/download/v#{version}/execute-#{version}-linux-x64.tar.gz"
      sha256 "REPLACE_WITH_SHA256_LINUX_X64"
    end
  end

  def install
    bin.install "bin/execute", "bin/execute-model", "bin/execute-applet"
    %w[execute-model.sha256 execute-applet.sha256].each do |sidecar|
      bin.install "bin/#{sidecar}" if File.exist?("bin/#{sidecar}")
    end

    pkgshare.install "manifests"
    pkgshare.install "docs" if Dir.exist?("docs")
    pkgshare.install "editors" if Dir.exist?("editors")
    pkgshare.install "README.md" if File.exist?("README.md")
    pkgshare.install "LICENSE" if File.exist?("LICENSE")

    bash_completion.install "completions/execute.bash" => "execute"
    zsh_completion.install "completions/_execute" => "_execute"
    fish_completion.install "completions/execute.fish" => "execute.fish"

    man1.install "man/execute.1"
  end

  def caveats
    <<~EOS
      Keep execute, execute-model, and execute-applet together in #{bin} with
      their manifests directory at #{pkgshare}/manifests.
      macOS release archives are currently unsigned and not notarized.
    EOS
  end

  test do
    assert_equal "execute #{version}", shell_output("#{bin}/execute --version").strip
    assert_match "printf", shell_output("#{bin}/execute applets list")
  end
end
