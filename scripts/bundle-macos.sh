#!/bin/sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd -P)
out=${1:-"$root/target/bundle"}
cargo=${CARGO:-cargo}
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
case $target_dir in
    /*) ;;
    *) target_dir="$root/$target_dir" ;;
esac

version=$(sed -n '/^\[workspace\.package\]$/,/^\[/s/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml")
app="$out/Fief.app"
if [ -e "$app" ]; then
    echo "$app already exists; move it away first" >&2
    exit 1
fi

/usr/bin/python3 "$root/scripts/third-party-notices.py" --check-licences "$cargo"
notices=$(/usr/bin/python3 "$root/scripts/third-party-notices.py" "$cargo")
(cd "$root" && "$cargo" build --locked --release --bins -p fief-app -p fief-host)

mkdir -p "$app/Contents/MacOS"
cp "$target_dir/release/fief" "$target_dir/release/fief-host" "$app/Contents/MacOS/"
resources="$app/Contents/Resources"
mkdir -p "$resources"
cp "$root/assets/fief.icns" "$root/LICENSE-MIT" "$root/LICENSE-APACHE" "$resources/"
cp "$root/assets/icons/LICENSE" "$resources/LICENSE-LUCIDE"
printf '%s\n' "$notices" > "$resources/THIRD-PARTY-NOTICES.txt"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Fief</string>
    <key>CFBundleDisplayName</key><string>Fief</string>
    <key>CFBundleIdentifier</key><string>dev.fief.app</string>
    <key>CFBundleIconFile</key><string>fief.icns</string>
    <key>CFBundleExecutable</key><string>fief</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$app/Contents/MacOS/fief-host"
codesign --force --sign - --requirements '=designated => identifier "dev.fief.app"' "$app"
echo "$app"
