# Daizy AppImage

Builds a portable AppImage for Daizy Browser.

## Requirements
- `cargo` toolchain
- `CEF_PATH` pointing to a CEF 158 build (default: `$HOME/.local/share/cef`)
- `appimagetool` in PATH

## Build

```sh
./appimage/build-appimage.sh
# or reuse an already-built binary:
./appimage/build-appimage.sh --no-build
```

Output: `appimage/out/Daizy-<version>-x86_64.AppImage`

Notes:
- The AppImage bundles the Daizy binary, required CEF libraries/resources, and most shared-library dependencies (excluding the host glibc stack).
- Build on an older baseline distro for best portability.
- The Chromium sandbox may require system setup (`chrome-sandbox` setuid root) depending on the target system.
