class FastText < Formula
  desc "Lightweight multi-frontend text editor with LSP, TextWrite scripting and VCS support"
  homepage "https://github.com/Fast-Text-editor/Fast-text-editor"
  version "0.9.7"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/Fast-Text-editor/Fast-text-editor/releases/download/v#{version}/fast-text-aarch64-apple-darwin.tar.gz"
      sha256 "00dc605d66697027b587f8c7c73d5effb2f47ccafc9da5a7d73bfa0dfac049c6"
    else
      url "https://github.com/Fast-Text-editor/Fast-text-editor/releases/download/v#{version}/fast-text-x86_64-apple-darwin.tar.gz"
      sha256 "e8eb02e756bb10431df7524a666a660eeb92f56b4175301bacb835ddab2a1f4c"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/Fast-Text-editor/Fast-text-editor/releases/download/v#{version}/fast-text-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "4daa61414d64eaadfa3a83a291e05e6653411a1f7284ce06fa1a48bcc6da38e2"
    else
      url "https://github.com/Fast-Text-editor/Fast-text-editor/releases/download/v#{version}/fast-text-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "9afc269ddf7195713e9217c6e106ae1a2552633bb4eaa4d11a67a56fdfc649c8"
    end
  end

  def install
    # Homebrew extracts a single-top-directory archive into the build
    # directory itself, so the binaries are either at the root or inside a
    # `fast-text-*` subdirectory depending on the Homebrew version.
    root = if File.exist?("fast-text")
      "."
    else
      Dir["fast-text-*"].find { |path| File.directory?(path) }
    end
    odie "expected the release archive to contain the fast-text binaries" if root.nil?

    %w[fast-text ft textwrite tw fast-text-gui].each do |binary|
      bin.install "#{root}/#{binary}"
    end
    prefix.install "#{root}/LICENSE", "#{root}/README.md"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/ft --version")
    assert_match version.to_s, shell_output("#{bin}/textwrite --version")
  end
end
