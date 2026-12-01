#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) echo "Supported Linux architectures are x86_64 and aarch64." >&2; exit 1 ;;
esac
if [ "$(uname -s)" != Linux ]; then
    echo "Run this script on Linux." >&2
    exit 1
fi
target="$arch-unknown-linux-gnu"
build_dir="${CARGO_TARGET_DIR:-target}"
cargo build --locked --release --package numworks --target "$target" --target-dir "$build_dir"
binary="$build_dir/$target/release/numworks"
app_id=io.github.Dotmazy.N120Emulator
asset="numworks-linux-$arch"
dist="$build_dir/dist"
package="$dist/staging/$asset"
install -Dm755 "$binary" "$package/bin/numworks"
install -Dm644 "linux/$app_id.desktop" "$package/share/applications/$app_id.desktop"
install -Dm644 "linux/$app_id.svg" "$package/share/icons/hicolor/scalable/apps/$app_id.svg"
install -m755 "$binary" "$dist/$asset"
tar -czf "$dist/$asset.tar.gz" -C "$package" bin share
printf '%s\n' "Executable: $dist/$asset" "Desktop archive: $dist/$asset.tar.gz"
