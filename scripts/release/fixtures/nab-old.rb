class Nab < Formula
  homepage "https://github.com/MikkoParkkola/nab"

  on_macos do
    on_arm do
      url "https://github.com/MikkoParkkola/nab/releases/download/v0.1.0/nab-aarch64-apple-darwin"
      sha256 "1111111111111111111111111111111111111111111111111111111111111111"
    end
    on_intel do
      url "https://github.com/MikkoParkkola/nab/releases/download/v0.1.0/nab-x86_64-apple-darwin"
      sha256 "2222222222222222222222222222222222222222222222222222222222222222"
    end
  end
  on_linux do
    on_arm do
      url "https://github.com/MikkoParkkola/nab/releases/download/v0.1.0/nab-aarch64-unknown-linux-gnu"
      sha256 "3333333333333333333333333333333333333333333333333333333333333333"
    end
    on_intel do
      url "https://github.com/MikkoParkkola/nab/releases/download/v0.1.0/nab-x86_64-unknown-linux-gnu"
      sha256 "4444444444444444444444444444444444444444444444444444444444444444"
    end
  end
end
