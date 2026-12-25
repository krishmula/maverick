#!/bin/sh
# Builds a universal Maverick.app for Apple silicon and Intel, then packs it as a zip and a disk
# image in target/dist. Pass prebuilt binary paths to skip compiling and only package them.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' app/Cargo.toml | head -n 1)
dist=target/dist
app="$dist/Maverick.app"

if [ "$#" -eq 0 ]; then
	targets="aarch64-apple-darwin x86_64-apple-darwin"
	built=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
	if command -v rustup >/dev/null; then
		rustup target add $targets
	fi
	set --
	for target in $targets; do
		cargo build --release --locked -p maverick --target "$target"
		set -- "$@" "$built/$target/release/maverick"
	done
fi

rm -rf "$dist"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create "$@" -output "$app/Contents/MacOS/maverick"
lipo "$app/Contents/MacOS/maverick" -verify_arch arm64 x86_64
chmod +x "$app/Contents/MacOS/maverick"
cp assets/icon/Maverick.icns "$app/Contents/Resources/Maverick.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Maverick</string>
	<key>CFBundleDisplayName</key><string>Maverick</string>
	<key>CFBundleIdentifier</key><string>dev.maverick.app</string>
	<key>CFBundleExecutable</key><string>maverick</string>
	<key>CFBundleIconFile</key><string>Maverick</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>11.0</string>
	<key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# Ad hoc signature: Apple Silicon refuses to run unsigned code.
codesign --force --deep --sign - "$app"

ditto -c -k --keepParent "$app" "$dist/Maverick-$version-universal.zip"
staging=$(mktemp -d)
cp -R "$app" "$staging/"
ln -s /Applications "$staging/Applications"
cp scripts/first-launch.txt "$staging/If Maverick does not open.txt"
hdiutil create -quiet -volname Maverick -srcfolder "$staging" -format UDZO -ov "$dist/Maverick-$version-universal.dmg"
rm -rf "$staging"

echo "$dist/Maverick-$version-universal.dmg"
echo "$dist/Maverick-$version-universal.zip"
