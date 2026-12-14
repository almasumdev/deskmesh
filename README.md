<div align="center">

<img src="assets/readme/hero.png" alt="DeskMesh: one keyboard, every screen" width="100%">

<br>

**Use one keyboard and mouse across all your computers. Windows, macOS and Linux, in any direction.**

[![Download](https://img.shields.io/github/v/release/almasumdev/deskmesh-downloads?label=download&color=1D4FD8&style=for-the-badge)](https://github.com/almasumdev/deskmesh-downloads/releases/latest)
[![Platforms](https://img.shields.io/badge/Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-0B1220?style=for-the-badge)](#install)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-B7410E?style=for-the-badge&logo=rust&logoColor=white)](#build-from-source)
[![License](https://img.shields.io/badge/license-PolyForm%20Noncommercial-4F7DF5?style=for-the-badge)](LICENSE)

[Download](https://github.com/almasumdev/deskmesh-downloads/releases/latest) · [Features](#features) · [Watch](#watch) · [Claude Code](#claude-code-across-your-computers) · [How it works](#how-it-works) · [Build from source](#build-from-source) · [Security](SECURITY.md)

</div>

---

DeskMesh is a software KVM. Put your computers side by side, push the mouse off the edge of one screen, and it carries on onto the next. The keyboard follows, and whatever you copy is already waiting on the other computer when you paste.

There's no server and no main computer. **Whichever computer you're sitting at is in charge**, and any of them can control any other. You can also **watch** another computer's screen in a window, and let **Claude Code** on one computer hand work to Claude Code on another.

<p align="center">
  <img src="assets/readme/flow.svg" alt="The mouse moving across a Linux laptop, a Windows PC and a Mac, with copied text travelling along" width="100%">
</p>

## Features

| | |
|---|---|
| 🖱️ **Seamless edges** | Push the pointer past a screen edge to move to the next computer. It lands exactly where your hand expects, with no jump. |
| 🔀 **Any-to-any** | Use the keyboard and mouse in front of you, wherever you are. Touch another computer's own mouse and it takes over at once. |
| 📋 **Shared clipboard** | Text, formatted text and images. Copy on one, paste on another, without crossing over first. Password-manager entries are never sent. |
| ⚡ **Fast on Wi-Fi** | Pointer movement travels on its own lane and makes up for anything the network drops, so Wi-Fi hiccups don't cost you precision. |
| 🔐 **Private by design** | End-to-end encrypted with TLS 1.3. Works only on your own network. No account, no cloud, no telemetry. |
| 🧭 **One shared layout** | Arrange the screens once on any computer, and every computer agrees. |
| ⌨️ **Keys keep their meaning** | ⌘ on a Mac keyboard stays ⌘, and the Windows key acts as ⌘ on a Mac. You can swap Ctrl and Cmd if you prefer. |
| 👁️ **Watch** | See another computer's screens and windows in a window of their own: zoom, follow its pointer, keep on top or go full screen. Pictures never slow the pointer down. |
| 🤖 **Claude Code, together** | Claude Code on one computer can ask Claude Code on another and get the answer back: a new conversation, an old one, or straight into a chat open on that screen. |
| 🔄 **Updates itself** | Signed updates, one click, nothing installed without asking. |

## See it

<table>
<tr>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/devices-dark.png">
  <img src="assets/readme/devices-light.png" alt="The Devices page showing which computer is in use">
</picture>
<p align="center"><b>Devices</b>: who's in control, at a glance</p>
</td>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/layout-dark.png">
  <img src="assets/readme/layout-light.png" alt="The Layout page with three screens in a row">
</picture>
<p align="center"><b>Layout</b>: drag the screens to match your desk</p>
</td>
</tr>
<tr>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/pairing-dark.png">
  <img src="assets/readme/pairing-light.png" alt="A new computer asking to connect, with a countdown">
</picture>
<p align="center"><b>Connect</b>: found by itself, one click to add</p>
</td>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/devices-open-dark.png">
  <img src="assets/readme/devices-open-light.png" alt="Per-computer permissions for control and clipboard">
</picture>
<p align="center"><b>Permissions</b>: choose what each computer may do</p>
</td>
</tr>
<tr>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/settings-dark.png">
  <img src="assets/readme/settings-light.png" alt="Settings for pointer speed, edges, scrolling and keys">
</picture>
<p align="center"><b>Settings</b>: pointer speed, edges, scrolling, keys</p>
</td>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/update-available-dark.png">
  <img src="assets/readme/update-available-light.png" alt="An update available, ready to install with one click">
</picture>
<p align="center"><b>Updates</b>: signed, one click</p>
</td>
</tr>
</table>

<p align="center"><sub>Follows your system's light or dark mode.</sub></p>

## Install

Download the file for your computer from the **[latest release](https://github.com/almasumdev/deskmesh-downloads/releases/latest)**, then install DeskMesh on every computer you want to share.

| System | File | Notes |
|---|---|---|
| **Windows 10 / 11** | `DeskMesh-…-windows-setup.exe` | Windows SmartScreen may warn about an unknown publisher: choose *More info → Run anyway*. |
| **macOS 12+** (Apple silicon and Intel) | `DeskMesh-…-macos.zip` | Unzip, move to Applications, then right-click → *Open* the first time. Allow **Accessibility** and **Input Monitoring** when asked. |
| **Linux** (Ubuntu, Debian) | `deskmesh-…-amd64.deb` | X11 and Wayland (GNOME 45+ or KDE Plasma 6.1+). Ubuntu 24.04 or newer. |
| **Linux** (Fedora, openSUSE) | `deskmesh-…-x86_64.rpm` | Same as above. |

Then open DeskMesh on each computer. They find each other on the network: click **Connect**, drag the screens into place under **Layout**, and move the mouse across.

> [!TIP]
> Computers must be on the same network, and UDP port **47031** must be open. The installers set up the firewall where they can.

### Shortcuts

| Shortcut | Does |
|---|---|
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>Esc</kbd> | Bring the pointer back to this computer |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>1</kbd>…<kbd>9</kbd> | Jump to a computer (1 is this one) |
| <kbd>Scroll Lock</kbd> or <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>L</kbd> | Lock the pointer to the computer it's on, for games and full-screen apps |

On a Mac, <kbd>Alt</kbd> is <kbd>⌥ Option</kbd>.

## Watch

Open the **Watch** page, or the Watch button beside a computer in the tray panel, to see any screen or window of another computer.

- **Its own window.** Move it, resize it (it keeps the screen's shape), keep it on top, or go full screen.
- **Zoom** from Fit up to 300% with <kbd>Ctrl</kbd> + scroll or a pinch. Zoomed in, the view follows the other computer's pointer, and a small map shows where you are.
- **Quality to suit the network:** Auto, Sharpest, Balanced or Smoothest, at 15, 30 or 60 pictures a second.
- **The pointer always comes first.** Pictures travel on a connection of their own and give way on busy Wi-Fi. Macs and Windows PCs compress them with their video hardware.

macOS asks once for **Screen Recording** the first time a Mac is watched. Linux on Wayland asks once which screens may be shared.

## Claude Code across your computers

DeskMesh gives [Claude Code](https://claude.com/claude-code) tools to work with Claude Code on your other computers. Ask Claude on your laptop to run the tests on your desktop, read a log on another machine, or check a change on Windows, and the answer comes back to the chat you're in.

**Set it up once on each computer:**

```sh
deskmesh agent on        # let your other computers send prompts here
deskmesh agent status    # shows the exact command to add DeskMesh to Claude Code
```

The `deskmesh` command is `/Applications/DeskMesh.app/Contents/MacOS/deskmesh` on a Mac and `C:\Program Files\DeskMesh\deskmesh.exe` on Windows; on Linux it's on the path. `agent status` prints a `claude mcp add …` command for that computer. Run it once, and every Claude Code chat there gets these tools:

| Tool | Does |
|---|---|
| `computers` | Your computers, and which take prompts |
| `claude_sessions` | The recent Claude Code conversations on a computer |
| `open_chats` | The Claude Code chats open in windows there right now |
| `ask_claude` | Send a prompt and get the answer: a **new** conversation, **continue** an old one, work in a **copy** of one, or type into an **open** chat, where it appears as a message from another Claude |
| `ask_result` | Collect the answer to a long job later |

- **Your network only.** Prompts and answers travel over the same encrypted DeskMesh connection, never through a server. It works without internet between your computers, and with each one signed in to a different Claude account. Claude itself still needs the internet to think.
- **Off until you turn it on,** per computer, with `deskmesh agent on`. `deskmesh agent off` stops it.
- **Each computer's own permissions.** Prompts run with that folder's Claude Code permission settings; anything needing approval is refused, as nobody is there to allow it. In an open chat, that chat's own settings apply, and its person sees the message.
- **Out of the way.** Claude runs at low priority, so the pointer and keyboard stay smooth while it works.
- Typing into open chats needs Claude Code 2.1.224 or newer on that computer.

## How it works

```mermaid
flowchart LR
    subgraph A["Computer you're using"]
        K["Keyboard and mouse"] --> E1["DeskMesh"]
    end
    subgraph B["Computer next to it"]
        E2["DeskMesh"] --> O["Pointer, keys and clipboard"]
    end
    E1 -- "QUIC + TLS 1.3, on your own network" --> E2
```

- **One encrypted connection per pair of computers**, always open, so moving across is instant. Every computer keeps a connection to every other one.
- **Pointer movement goes as datagrams** that are never resent, so a lost packet never holds up newer movement. Each one also carries the total distance so far, so the next packet makes up for any that were lost.
- **Keys, clicks and control messages go on an ordered stream**, and copied items on separate low-priority streams, so a big image never delays a keypress.
- **Discovery uses mDNS** on your local network. Computers can also be added by address.
- **Watch pictures go on a connection of their own**, as H.264, with at most two on the way at once, so they never queue ahead of the pointer.
- **Identity is a key made on each computer.** Once two computers connect, each remembers the other's key, and a different computer can't pretend to be it.

The code is a Rust workspace:

| Crate | Does |
|---|---|
| `deskmesh-proto` | Messages between computers and the key code tables |
| `deskmesh-net` | Identity, discovery, pairing and QUIC connections |
| `deskmesh-core` | The engine that decides which computer is in control, plus clipboard sync |
| `deskmesh-platform` | Capturing and injecting input, the clipboard and screens, for each system |
| `deskmesh-watch` | Screen capture, H.264 compression and the pictures for Watch |
| `deskmesh-app` | The app, tray panel, updates and the Claude Code tools (`deskmesh mcp`), with a [Slint](https://slint.dev) interface |
| `deskmesh-update-key` | Makes the key that signs updates, and signs each release |

## Build from source

You need [Rust](https://rustup.rs) 1.90 or newer.

```sh
git clone https://github.com/almasumdev/deskmesh
cd deskmesh
cargo run --release -p deskmesh-app
```

On Linux, install the build dependencies first:

```sh
sudo apt install pkg-config libfontconfig1-dev   # Debian / Ubuntu
```

Run the tests, including hands-off self-tests that need no clicking:

```sh
cargo test --workspace
cargo run -p deskmesh-app -- selftest net
```

Installers are built by [`packaging/`](packaging) and the [release workflow](.github/workflows/release.yml).

## Roadmap

- [x] Keyboard and mouse across Windows, macOS and Linux (X11 and Wayland)
- [x] Clipboard: text, formatted text and images
- [x] Pass-through: go from one computer through another to a third
- [x] Signed self-update
- [x] Watch: see another computer's screens and windows
- [x] Claude Code on one computer working with Claude Code on another
- [ ] Copying files between computers
- [ ] Signed installers (no first-run warnings)
- [ ] More languages

Ideas and bug reports are welcome in [issues](https://github.com/almasumdev/deskmesh/issues).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Found a security problem? Please follow [SECURITY.md](SECURITY.md) rather than opening a public issue.

## License

DeskMesh is **source-available** under the [PolyForm Noncommercial License 1.0.0](LICENSE): free to use, read, change and share for personal and other non-commercial purposes. Commercial use isn't allowed.

Third-party components keep their own licenses. See [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

<div align="center">
<br>
<sub>Made by <a href="https://github.com/almasumdev">Masum</a>. If DeskMesh saves you a few trips between keyboards, a ⭐ helps others find it.</sub>
</div>
