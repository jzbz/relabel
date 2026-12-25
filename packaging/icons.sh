#!/bin/sh
# Re-render the PNG icons and Windows .ico from bz.jz.relabel.svg.
# Run after editing the SVG.
#
# The raster icons are committed rather than generated at build time because
# Flathub builds offline and its AppStream step has no SVG loader, and Windows
# runners ship no librsvg.
set -eu
cd "$(dirname "$0")/../crates/relabel-gui/desktop"
for size in 64 128 256; do
    rsvg-convert -w "$size" -h "$size" bz.jz.relabel.svg -o "bz.jz.relabel-$size.png"
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rsvg-convert -w 256 -h 256 bz.jz.relabel.svg -o "$tmp/icon.png"
python3 -c "
from PIL import Image
Image.open('$tmp/icon.png').convert('RGBA').save(
    'bz.jz.relabel.ico', format='ICO',
    sizes=[(16,16),(24,24),(32,32),(48,48),(64,64),(128,128),(256,256)])
"

echo "rendered 64, 128 and 256 px PNG icons and bz.jz.relabel.ico from bz.jz.relabel.svg"
