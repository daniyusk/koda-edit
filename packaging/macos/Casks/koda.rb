cask "koda" do
  version "0.1.0"
  sha256 "REPLACE_WITH_DMG_SHA256"

  url "https://github.com/koda-edit/koda-edit/releases/download/v#{version}/Koda-#{version}-universal.dmg"
  name "Koda"
  desc "High-performance GPU and terminal code editor"
  homepage "https://github.com/koda-edit/koda-edit"

  depends_on macos: ">= :monterey"

  app "Koda.app"
  binary "#{appdir}/Koda.app/Contents/MacOS/koda"
  binary "#{appdir}/Koda.app/Contents/MacOS/koda-tui"

  zap trash: [
    "~/Library/Application Support/koda",
    "~/.config/koda-edit",
  ]
end
