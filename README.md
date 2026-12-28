<p align="center">
  <img src="crates/rz-app/assets/pulso-icon.svg" width="84" alt="Pulso logo" />
</p>

<h1 align="center">Pulso</h1>

<p align="center">
  <strong>Native Linux WhatsApp desktop client built with Rust & Slint.</strong><br/>
  Zero Electron. Pure native performance. Dracula-inspired UI.
</p>

<p align="center">
  <strong>English</strong> · <a href="README.pt-BR.md">Português (BR)</a> · <a href="https://fksegundo.github.io/pulso/">Website</a> · <a href="https://fksegundo.github.io/pulso/cli/">CLI Docs</a> · <a href="https://github.com/fksegundo/pulso/releases/latest">Download</a>
</p>

---

> **Disclaimer:** Pulso is an independent, unofficial open-source WhatsApp client implementing the WhatsApp Web multi-device protocol. It is not affiliated with or endorsed by Meta or WhatsApp. Use at your own discretion.

## Screenshots

### Pairing / Connection
<p align="center">
  <img src="docs/assets/pairing-screen.png" width="760" alt="Pulso QR pairing screen" />
</p>

### Chats
<p align="center">
  <img src="docs/assets/chat-screen.png" width="760" alt="Pulso main chat interface" />
</p>

### Status
<p align="center">
  <img src="docs/assets/status-screen.png" width="760" alt="Pulso Status screen" />
</p>

### Settings
<p align="center">
  <img src="docs/assets/settings-screen.png" width="760" alt="Pulso Settings screen" />
</p>

## Features

- **Native & Lightweight**: Written in Rust with a hardware-accelerated [Slint](https://slint.dev/) UI (Skia) and local SQLite + FTS5 storage — no Electron, no Chromium.
- **End-to-End Encryption**: Custom sans-IO implementation of the Noise handshake, X3DH, Double Ratchet, and Group Sender Keys.
- **Full Messaging Experience**:
  - 1:1 chats and groups with delivery/read ticks (`✓` / `✓✓`), typing indicators, and online presence
  - Reply, edit, react, pin, multi-message forward, copy (full or partial text selection), delete for me, and delete for everyone
  - Rich media: images, videos, documents, stickers, GIFs, inline voice notes with waveform playback, and microphone/camera capture
  - WhatsApp Status (Stories) viewer and publisher
- **Multilingual Interface**: Instant live switching between **English**, **Português**, and **Español** in Settings.
- **System Tray & Background Sync**: Close to the Linux system tray while keeping sync and desktop notifications running in the background.
- **Search & Contact Sharing**: Global message search, in-chat search, WhatsApp contact lookup by name or number, and clickable vCard contact sharing.
- **Safe Built-in Updater**: Checks [GitHub Releases](https://github.com/fksegundo/pulso/releases) for new versions and **always asks for your permission** before downloading and updating your AppImage or standalone binary.
- **Command-Line Interface (`pulso-cli`)**: Run a lightweight headless daemon (zero GUI dependencies) or control a running Pulso Desktop instance via Unix socket, with `--json` output and real-time NDJSON event streaming (`listen`) for scripts and local AI agents.

## Installation

### AppImage (Recommended for Linux)

1. Download the latest `Pulso-*-x86_64.AppImage` from [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest).
2. Make it executable and run:

```bash
chmod +x Pulso-*-x86_64.AppImage
./Pulso-*-x86_64.AppImage
```

### Standalone Binary

Download `pulso-*-linux-x86_64.tar.gz` from [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest), extract, and run `./pulso`.

### Build from Source

Requires Rust (`rust-toolchain.toml` specifies the toolchain) and standard Linux graphics/audio development libraries (Skia/Wayland/X11/OpenGL). Optional runtime tools: `ffmpeg` / `ffplay` (video thumbnails & audio playback), `wl-copy` or `xclip` (clipboard).

```bash
git clone https://github.com/fksegundo/pulso.git
cd pulso
cargo build --release -p rz-app
./target/release/rz-app
```

## CLI (`pulso-cli`)

`pulso-cli` lets you send/receive messages, search chats, manage groups, and stream real-time events from the terminal — either by **controlling a running Pulso Desktop** or by running its own **headless daemon** (no Slint/Wayland/X11 dependencies).

### Install

Download `pulso-cli-*-linux-x86_64.tar.gz` from [GitHub Releases](https://github.com/fksegundo/pulso/releases) (`cli-v*` tags), or install via Cargo:

```bash
cargo install --git https://github.com/fksegundo/pulso pulso-cli
```

### Quickstart

```bash
# Headless mode (prints a QR code in the terminal on first run; skip if Pulso Desktop is already open)
pulso-cli daemon

pulso-cli status
pulso-cli send 5511999999999 "hello from the terminal"
pulso-cli chats --unread --json
pulso-cli listen --events message --json   # real-time NDJSON stream for local agents & scripts
```

See the full command reference in [`crates/pulso-cli/README.md`](crates/pulso-cli/README.md), the [CLI documentation site](https://fksegundo.github.io/pulso/cli/), and the low-level Unix socket spec in [`crates/rz-control/PROTOCOL.md`](crates/rz-control/PROTOCOL.md).

## Architecture

| Crate | Responsibility |
|---|---|
| `crates/rz-binary` | JIDs, binary XML nodes, token maps (sans-IO) |
| `crates/rz-noise` | Noise protocol handshake and encrypted framing (sans-IO) |
| `crates/rz-signal` | X3DH, Double Ratchet, and Group Sender Keys (sans-IO) |
| `crates/rz-proto` | Protobuf message definitions (`prost`) |
| `crates/rz-client` | Connection, QR pairing, messaging, app state sync, media |
| `crates/rz-store` | SQLite persistence for keys, chats, messages, FTS5 search, and `flock` lock |
| `crates/rz-control` | NDJSON control protocol (server & client) over Unix domain socket |
| `crates/pulso-cli` | Headless daemon and command-line interface for automation & local agents |
| `crates/rz-app` | Slint desktop UI, i18n, settings, media I/O, and updater |

## Roadmap

Planned features for future releases (no fixed timelines):

- **Audio & Video Calls**: Native peer-to-peer voice and video calling integration.
- **Multi-Account Support**: Connect and switch between multiple WhatsApp accounts directly from Settings → Accounts.

## License

Released under the [MIT License](LICENSE).
