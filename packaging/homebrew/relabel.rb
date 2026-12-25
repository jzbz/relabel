cask "relabel" do
  version "0.1.0"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/jzbz/relabel/releases/download/v#{version}/relabel-v#{version}-macos-universal.zip"
  name "relabel"
  desc "Design and print labels on thermal label printers"
  homepage "https://github.com/jzbz/relabel"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: ">= :big_sur"

  app "relabel.app"

  zap trash: [
    "~/Library/Application Support/relabel",
    "~/Library/Saved Application State/bz.jz.relabel.savedState",
  ]
end
