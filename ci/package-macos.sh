#!/bin/sh
# Native CLI archive for the updater and a separate Finder application.
set -eu
target=${1:?target}
exe=${2:?binary}
out=${3:?output}
case "$target" in
    x86_64-apple-darwin) arch=x86_64 ;;
    aarch64-apple-darwin) arch=arm64 ;;
    *) exit 1 ;;
esac
test "$(uname -m)" = "$arch"
test "$(lipo -archs "$exe")" = "$arch"
version=$("$exe" --version | awk '{print $2}')
number=${version%%-*}
root=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
name=robotou-$target
dir=$work/$name
mkdir -p "$out" "$dir/assets/icon" "$dir/docs/architecture"
cp "$exe" "$dir/robotou"
cp "$root/README.md" "$root/README.zh-CN.md" "$dir/"
cp "$root/assets/icon/robotou.png" "$dir/assets/icon/"
for view in agent-ssh-review mail-body planner-month sql memo workspace-ux-preview memo-list connections; do
    cp "$root/docs/architecture/desktop-$view.png" "$dir/docs/architecture/"
done
codesign --force --sign - --identifier com.12tall.robotou.cli "$dir/robotou"
codesign --verify --strict "$dir/robotou"
COPYFILE_DISABLE=1 tar czf "$out/$name.tar.gz" -C "$work" "$name"

app=$work/Robotou.app
bundle=$app/Contents
mkdir -p "$bundle/MacOS" "$bundle/Resources"
cp "$exe" "$bundle/MacOS/robotou"
icons=$work/Robotou.iconset
mkdir "$icons"
for size in 16 32 128 256 512; do
    cp "$root/assets/icon/robotou-$size.png" "$icons/icon_${size}x${size}.png"
    sips -z "$((size * 2))" "$((size * 2))" "$root/assets/icon/robotou-512.png" \
        --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$bundle/Resources/Robotou.icns"
cat >"$bundle/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Robotou</string>
<key>CFBundleIdentifier</key><string>com.12tall.robotou</string>
<key>CFBundleExecutable</key><string>robotou</string>
<key>CFBundleIconFile</key><string>Robotou</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>$number</string>
<key>CFBundleShortVersionString</key><string>$number</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
plutil -lint "$bundle/Info.plist"
codesign --force --sign - "$app"
codesign --verify --strict "$app"
ditto -c -k --keepParent "$app" "$out/Robotou-$arch.app.zip"
