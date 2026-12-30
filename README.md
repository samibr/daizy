# Daizy

Daizy is a minimal, privacy-focused desktop web browser. It uses the Chromium engine (CEF) for page rendering, with its own GTK interface written in Rust.

## Features

- Tabbed browsing with pinned tabs, session restore, recently closed tab (`Ctrl+Shift+T`), and tab duplication
- Ad/tracker blocking (EasyList + EasyPrivacy based)
- Privacy panel with blocked-request counts and per-site blocking control
- Per-site permissions for camera, microphone, location, and notifications (default deny, rememberable decisions)
- Find in page (`Ctrl+F`) with match count
- Downloads window with pause/resume/cancel
- Private (incognito) tabs
- Built-in dark mode toggle
- KeePassXC-compatible autofill integration
- No Google favicon fallback; DNS-over-HTTPS is opt-in (system DNS by default)

## Install

### AUR (Arch Linux)

```sh
yay -S daizy-browser-bin
# or
paru -S daizy-browser-bin
```

### AppImage

Download the AppImage from the Releases page, make it executable, and run it:

```sh
chmod +x Daizy-*-x86_64.AppImage
./Daizy-*-x86_64.AppImage
```

### Build from source

Requirements:
- Rust toolchain
- GTK 3 development libraries
- A CEF 158 binary distribution

```sh
# Build
CEF_PATH=/path/to/cef cargo build --release

# Run
export LD_LIBRARY_PATH=/path/to/cef${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
./target/release/daizy-browser
```

You can also use `./run.sh` (set `CEF_PATH` if needed).

## Keyboard shortcuts

- `Ctrl+T` new tab, `Ctrl+W` close tab, `Ctrl+Shift+T` reopen closed tab
- `Ctrl+L` focus address bar, `Ctrl+F` find in page
- `Ctrl+R` reload, `Ctrl+H` history, `Ctrl+J` downloads
- `Ctrl+P` print, `Ctrl+Shift+P` privacy panel
- `Ctrl+Tab` / `Ctrl+Shift+Tab` switch tabs
- `Ctrl++` / `Ctrl+-` / `Ctrl+0` zoom
- `Ctrl+Q` quit

## Sandbox (recommended)

Daizy uses Chromium’s sandbox when a setuid-root `chrome-sandbox` helper is available. This improves security.

- **AUR package:** the package installs `chrome-sandbox` with the correct permissions.
- **Build from source / local CEF:** set permissions on the `chrome-sandbox` file inside your CEF directory:

```sh
sudo chown root:root /path/to/cef/chrome-sandbox
sudo chmod 4755 /path/to/cef/chrome-sandbox
```

- **AppImage:** AppImage cannot set these permissions automatically. For proper sandboxing, prefer the AUR/native package. If you use the AppImage, make sure you have a trusted setuid-root `chrome-sandbox` available on your system (same commands as above, pointing to the actual `chrome-sandbox` file you use).

To check sandbox status, run with `DAIZY_DEBUG=1`.

## Configuration

Daizy stores user data in the standard config/cache directories:

- Config: `~/.config/daizy/`
- Cache: `~/.cache/daizy/`

Relevant files include session/tabs state, search settings, site blocking settings (`privacy.conf`), site permissions (`permissions.conf`), and optional DoH config (`doh.conf`).

## License

MIT. See [LICENSE](LICENSE).
