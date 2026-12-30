#!/usr/bin/env bash
#
# Build an AppImage for Daizy Browser.
#
# Usage:
#   ./appimage/build-appimage.sh            # build binary + AppImage
#   ./appimage/build-appimage.sh --no-build # reuse target/release/daizy-browser
#
# Requirements:
#   - cargo/rust toolchain (unless --no-build)
#   - CEF_PATH pointing to CEF 158 binaries (default: $HOME/.local/share/cef)
#   - appimagetool in PATH
#   - coreutils, file, ldd

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$script_dir/.." && pwd)"
cd "$root"

build=1
if [[ "${1:-}" == "--no-build" ]]; then
    build=0
elif [[ -n "${1:-}" ]]; then
    echo "usage: ${0##*/} [--no-build]" >&2
    exit 2
fi

version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)"
if [[ -z "$version" ]]; then
    echo "Could not read version from Cargo.toml" >&2
    exit 1
fi

arch="$(uname -m)"
if [[ "$arch" != "x86_64" ]]; then
    echo "This script currently targets x86_64 (got $arch)." >&2
    exit 1
fi

cef_path="${CEF_PATH:-$HOME/.local/share/cef}"
if [[ ! -d "$cef_path" ]]; then
    echo "CEF_PATH not found: $cef_path" >&2
    exit 1
fi

if [[ "$build" -eq 1 ]]; then
    echo "==> Building daizy-browser $version (release, locked)"
    CEF_PATH="$cef_path" cargo build --release --locked
fi

bin="$root/target/release/daizy-browser"
if [[ ! -x "$bin" ]]; then
    echo "Missing binary: $bin" >&2
    exit 1
fi

echo "==> Verifying binary"
LD_LIBRARY_PATH="$cef_path${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" "$bin" --version || true

out_dir="$script_dir/out"
appdir="$out_dir/AppDir"
rm -rf "$appdir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/lib" "$appdir/usr/lib/cef" \
         "$appdir/usr/share/applications" "$appdir/usr/share/icons/hicolor/256x256/apps"

echo "==> Assembling AppDir"
install -m755 "$bin" "$appdir/usr/bin/daizy-browser"
install -m644 "$script_dir/assets/daizy.desktop" "$appdir/usr/share/applications/daizy.desktop"
install -m644 "$script_dir/assets/daizy.png" "$appdir/usr/share/icons/hicolor/256x256/apps/daizy.png"
cp "$script_dir/assets/daizy.desktop" "$appdir/daizy.desktop"
cp "$script_dir/assets/daizy.png" "$appdir/daizy.png"
cp "$script_dir/assets/daizy.png" "$appdir/.DirIcon"

echo "==> Bundling CEF runtime"
# Core CEF runtime files/resources needed at runtime.
for f in libcef.so libvk_swiftshader.so libvulkan.so.1 chrome-sandbox \
         icudtl.dat resources.pak chrome_100_percent.pak chrome_200_percent.pak \
         v8_context_snapshot.bin vk_swiftshader_icd.json; do
    if [[ -e "$cef_path/$f" ]]; then
        cp -a "$cef_path/$f" "$appdir/usr/lib/cef/"
    fi
done
if [[ -d "$cef_path/locales" ]]; then
    cp -a "$cef_path/locales" "$appdir/usr/lib/cef/"
fi

cat > "$appdir/AppRun" << 'APPRUN'
#!/usr/bin/env bash
set -e
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="$HERE/usr/bin:$PATH"
export LD_LIBRARY_PATH="$HERE/usr/lib/cef:$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export CEF_PATH="$HERE/usr/lib/cef"
exec "$HERE/usr/bin/daizy-browser" "$@"
APPRUN
chmod +x "$appdir/AppRun"

echo "==> Bundling shared libraries (excluding core glibc/ld-linux)"
exclude='linux-vdso|ld-linux|libc\.so|libm\.so|libdl\.so|libpthread\.so|librt\.so|libresolv\.so|libutil\.so|libnss_|libthread_db'
{
  LD_LIBRARY_PATH="$cef_path${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ldd "$bin" | awk '/=> \// {print $3} /^\// {print $1}'
} | sort -u | while read -r lib; do
    base="$(basename "$lib")"
    if echo "$base" | grep -Eq "$exclude"; then
        continue
    fi
    # Keep bundled CEF libs in usr/lib/cef, others in usr/lib.
    if [[ "$lib" == "$cef_path"* ]]; then
        continue
    fi
    if [[ ! -e "$appdir/usr/lib/$base" ]]; then
        cp -L "$lib" "$appdir/usr/lib/$base" || true
    fi
done

echo "==> Bundled libs:"
ls -1 "$appdir/usr/lib" | head -40 || true

appimagetool_bin="$(command -v appimagetool 2>/dev/null || command -v appimagetool-x86_64.AppImage 2>/dev/null || true)"
if [[ -z "$appimagetool_bin" ]]; then
    cat >&2 <<EOF

ERROR: appimagetool not found.

The AppDir was assembled at:
  $appdir

To produce the .AppImage, install appimagetool and re-run:
  https://github.com/AppImage/appimagetool/releases

Then run:
  ARCH=x86_64 appimagetool "$appdir" "$out_dir/Daizy-$version-x86_64.AppImage"
EOF
    exit 1
fi

echo "==> Packaging AppImage with: $appimagetool_bin"
mkdir -p "$out_dir"
export ARCH=x86_64
export VERSION="$version"
"$appimagetool_bin" "$appdir" "$out_dir/Daizy-$version-x86_64.AppImage"

echo ""
echo "==> Done"
echo "AppImage: $out_dir/Daizy-$version-x86_64.AppImage"
