<p align="center">
  <img src="assets/fast-text-logo.svg" alt="Fast Text logo — a copper Rust glyph on a slate editor chassis" width="128" />
</p>

# Fast Text

<img width="1556" height="941" alt="fast" src="https://github.com/user-attachments/assets/78e66a72-a1b1-462f-8183-369c0ff9fb68" />

[![CI](https://github.com/Fast-Text-editor/Fast-text-editor/actions/workflows/ci.yml/badge.svg)](https://github.com/Fast-Text-editor/Fast-text-editor/actions/workflows/ci.yml)
[![Release](https://github.com/Fast-Text-editor/Fast-text-editor/actions/workflows/release.yml/badge.svg)](https://github.com/Fast-Text-editor/Fast-text-editor/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.77%2B-orange.svg)](https://www.rust-lang.org)

**A zero-bloat, multi-frontend text editor in Rust — Terminal (TUI), Native GUI, and Web/WASM — with built-in LSP, 340+ languages, and an embedded scripting & automation language.**

## Showcase

| Editing and the command palette | Nested split panes |
| --- | --- |
| ![Typing Rust code and running a TextWrite command](assets/demo-edit.gif) | ![Two panes with focus switching](assets/demo-splits.gif) |

## Why Fast Text?

- **One Engine, Three Frontends:** The same rope-based core, themes, and keybindings power Terminal (`ratatui`), Desktop (`egui`), and Browser (WASM).
- **Batteries Included, Zero Config:** Built-in LSP auto-detection, 340+ languages, an embedded PTY terminal (`Alt+C`), and 47 ready-to-use plugins.
- **Programmable Automations (TextWrite):** Script edits, custom themes, and timed UI automations in a clean, built-in language (or Rhai).
- **Optional Vim Layer (`Alt+V`):** Switch seamlessly between modern editor shortcuts and Vim modal editing.
- **Sandboxed Plugins:** Scripts declare capabilities (`read`, `edit`, `save`, …) in a leading comment or `ft.toml`; anything outside the grant is refused and reported.
- **Indentation Folds & Session Restore:** Collapse blocks with `Alt+Z`; tabs, split layout, cursors, scroll, and folds reopen where you left them when `ft` starts with no file arguments.
- **In-editor Diff View:** Compare the buffer against the git index (including unsaved edits) with unified or side-by-side layouts and a resizable divider.

## Install

### Homebrew (macOS and Linux)

```sh
brew install Fast-Text-editor/tap/fast-text
```

### Scoop (Windows)

```powershell
scoop bucket add fast-text https://github.com/Fast-Text-editor/scoop-bucket
scoop install fast-text
```

### WinGet (Windows)

```powershell
winget install --id FastTextEditor.FastText --exact
```

### AUR (Arch Linux)

```sh
yay -S fast-text-bin
```

> The AUR package is being published; AUR account registration is
> temporarily closed upstream. Until `fast-text-bin` appears on AUR, build
> it directly from the PKGBUILD in this repository:
>
> ```sh
> git clone https://github.com/Fast-Text-editor/Fast-text-editor.git
> cd Fast-text-editor/packaging/aur && makepkg -si
> ```

### Debian / Ubuntu (.deb)

Download the `.deb` for your architecture from the
[releases page](https://github.com/Fast-Text-editor/Fast-text-editor/releases)
(the asset is named `fast-text_<version>_<arch>.deb`):

```sh
sudo apt install ./fast-text_*_amd64.deb
```

### Fedora / RHEL (.rpm)

Download the `.rpm` for your architecture from the
[releases page](https://github.com/Fast-Text-editor/Fast-text-editor/releases)
(the asset is named `fast-text-<version>.<arch>.rpm`):

```sh
sudo dnf install ./fast-text-*.x86_64.rpm
```

### Nix

```sh
nix run github:Fast-Text-editor/Fast-text-editor        # run without installing
nix profile install github:Fast-Text-editor/Fast-text-editor
```

The flake packages the prebuilt release binaries for `x86_64-linux`,
`aarch64-linux`, `x86_64-darwin` and `aarch64-darwin`, and exposes a dev shell
with Rust and the GUI build dependencies (`nix develop`).

### Cargo (from crates.io)

```sh
cargo install fast-text-tui   # installs fast-text and ft
cargo install fast-text-gui   # installs fast-text-gui
cargo install textwrite       # installs textwrite and tw
```

Or download the prebuilt release binaries instead of compiling:

```sh
cargo binstall fast-text-tui
```

### Install script

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/Fast-Text-editor/Fast-text-editor/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/Fast-Text-editor/Fast-text-editor/main/install.ps1 | iex
```

### Quick start

```sh
ft file.rs          # open a file
ft -O a.rs b.rs     # open as split panes
ft --gui file.rs    # launch native GUI (if installed)
fast-text --init-config   # write config.toml, 12 themes and 47 plugins to disk
```

<details>
<summary>Install options & build from source</summary>

### Installer flags

| Flag | Effect |
| --- | --- |
| `--prefix DIR` | Install under `DIR` (default `$HOME/.local`, or `/usr/local` as root) |
| `--bin-dir DIR` | Put executables in `DIR` instead of `PREFIX/bin` |
| `--from-source` | Skip prebuilt release and build with cargo |
| `--version TAG` | Install a specific release tag |
| `--gui` / `--no-gui` | Install or skip `fast-text-gui` |
| `--no-modify-path` | Do not edit shell rc files |

### Build from source

```sh
cargo run -p fast-text-tui -- file.rs
cargo run -p fast-text-gui -- file.rs   # needs X11/Wayland display
cargo run -p textwrite -- script.tw
cargo test
./web/serve.sh
```

`cargo install --path crates/fast-text-tui` installs `fast-text` and `ft`.
`cargo install --path crates/fast-text-gui` installs `fast-text-gui`.

</details>

## Layout

```text
fast-text/
├── crates/
│   ├── fast-text-core/      # rope buffer, edits, undo/redo, find, fuzzy match
│   ├── fast-text-syntax/    # stateful, dependency-free syntax highlighting
│   ├── fast-text-theme/     # shared TOML theme schema (TUI/GUI/Web)
│   ├── fast-text-plugin/    # Rhai/TextWrite bridge, shared keymap
│   ├── fast-text-lsp/       # minimal Language Server Protocol client
│   ├── fast-text-tui/       # terminal frontend (ratatui) — fast-text / ft
│   ├── fast-text-gui/       # native desktop frontend (egui/eframe)
│   ├── fast-text-wasm/      # WebAssembly bindings
│   ├── fast-text-textwrite/ # TextWrite editor scripting bridge
│   └── textwrite/           # TextWrite language — textwrite / tw
├── docs/                    # scripting, keybindings, plugins, TextWrite docs
├── plugins/                 # example Rhai/TextWrite plugins
├── automations/             # one-shot TextWrite demos for Alt+R
└── web/                     # browser frontend
```

## By the numbers

| | |
| --- | --- |
| **Core model** | Rope-based buffer (`ropey`) with persistent undo, multi-cursor, and fuzzy matching |
| **Syntax** | Dependency-free, stateful line highlighter; curated core + 340+ generated language entries from Helix |
| **Frontends** | 1 engine, 3 user frontends (TUI, GUI, WASM) + embeddable core crate |
| **Extensibility** | 47 first-party TextWrite plugins, Rhai/TextWrite scripting, custom TOML themes |
| **LSP** | Built-in client with auto-detection and install hints; `FAST_TEXT_LSP=0` disables it |

> Exact binary size/startup depend on platform and build flags. Fast Text avoids heavy C syntax-binding dependencies and keeps editing logic in a shared Rust core.

## Core features

### Language support & LSP
- **340+ languages** via curated definitions plus a Helix-generated registry.
- **Game-engine languages**: GDScript, Godot Shader, Luau, GML, Verse, UnrealScript, AngelScript, Squirrel, HLSL, ShaderLab, Yarn, Metal, Cg, CUDA, QuakeC, ZScript, ACS, and Ren'Py, plus Lua, Haxe, Ink, Wren, Teal, GLSL, WGSL, and SourcePawn from the generated registry.
- **Built-in LSP client** for completion, hover, definition, formatting, code actions, rename, and symbols.
- Missing-server hints show the exact install command; Fast Text never installs tools without consent. Disable with `FAST_TEXT_LSP=0`.

### Terminal, editing, and workflows
- **Embedded PTY terminal** (`Alt+C`) with ANSI, scrollback, and full-screen program support.
- **One-click Run** (`Ctrl+F5`, or the ▶ Run button) for the active file, plus a DAP debugger: `F5` start/continue, `F9` breakpoints, `F10`/`F11` stepping, variables, watches, registers and disassembly.
- **Nested split panes** (`ft -O ...`), tabs, mouse editing, multi-cursor, macros, find-in-files.
- **Git and Jujutsu aware**: in-memory gutter marks, explorer badges, status counts, and hunk navigation, revert and commit commands.
- **Fuzzy file finder** (`Ctrl+F`) and **command palette** (`Ctrl+P`).
- **IDE navigation**: a Problems panel (`Ctrl+Shift+M`), find references (`Shift+F12`), go to implementation (`Ctrl+F12`), workspace symbols (`Alt+Shift+O`), plus *Run tests* and *Build project* commands.
- **OpenCode integration**: a live bridge lets OpenCode read and edit the running buffer, palette commands fix the selection or file with diagnostics, and files changed on disk reload in real time (`Ctrl+R` forces it).

### Plugins, themes, and scripting
- **47 first-party plugins** installable from the plugin manager (`Alt+M`).
- **12 built-in themes** (including a VS Code Dark+ palette) + custom TOML themes in `~/.config/fast-text/themes/`.
- **TextWrite** for scripts/automations (`Ctrl+E`, `Alt+R`) and **Rhai** for plugins.

See: [Keybindings](docs/keybindings.md) · [Plugins & themes](docs/plugins.md) · [TextWrite](docs/textwrite.md) · [Scripting bridge](docs/scripting.md) · [OpenCode integration](docs/opencode.md)

## Power shortcuts

| Key | Action | Key | Action |
| --- | --- | --- | --- |
| `Ctrl+P` | Command palette | `Ctrl+F` | Fuzzy file finder |
| `Alt+C` | Terminal panel | `Alt+V` | Toggle Vim layer |
| `Alt+M` | Plugin manager | `Alt+R` | Run TextWrite automation |
| `Ctrl+D` | Select next occurrence | `Ctrl+S` | Save |

<details>
<summary>View all default keybindings & command IDs</summary>

See the full table and rebinding guide in [docs/keybindings.md](docs/keybindings.md).

</details>

## Configuration

Config file: `$XDG_CONFIG_HOME/fast-text/config.toml` (usually `~/.config/fast-text/config.toml`).
Override with `FAST_TEXT_CONFIG` or `--config PATH`.

```toml
[editor]
theme = "dark"        # dark, light, gojo, monokai, ...
sidebar = false
lsp = true
vim = false

[console]
windows = "default"   # default | cmd | powershell | pwsh
linux = "default"
macos = "default"

[keys]
"ctrl+shift+s" = "save_as"
"alt+w" = "close"
```

<details>
<summary>Updates, release assets, and environment variables</summary>

### Updates

- Fast Text checks GitHub releases on startup (throttled to once/day). Disable with `[update] check = false` or `FAST_TEXT_UPDATE_CHECK=0`.
- Manual check: `Alt+U` in TUI/GUI.
- CLI: `fast-text update [--check] [--yes] [--version TAG]`.

### Release assets

Tagged releases publish `fast-text-<target>.tar.gz` (or `.zip` on Windows) for:
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`,
`aarch64-apple-darwin`, `x86_64-pc-windows-msvc`.

### Useful environment variables

| Variable | Effect |
| --- | --- |
| `FAST_TEXT_CONFIG` | Override config file path |
| `FAST_TEXT_LSP=0` | Disable LSP |
| `FAST_TEXT_UPDATE_CHECK=0` | Disable startup update checks |
| `FAST_TEXT_LOG` | LSP log path (`1`/`true` for default path) |

</details>

## Frontends

| Frontend | Crate | Notes |
| --- | --- | --- |
| **Terminal** | `fast-text-tui` | ratatui TUI, `fast-text` / `ft` binaries |
| **Desktop** | `fast-text-gui` | egui/eframe native window |
| **Web** | `fast-text-wasm` + `web/` | Engine compiled to WASM |
| **Library** | `fast-text-core` | Embeddable editing engine |

All frontends share the same core semantics, keymap, and TOML theme schema.

## Engine design

- **Buffer**: `ropey` rope with load/save, dirty tracking, revision counter.
- **Document**: cursor movement, goal column, selections, undo/redo, find/replace, multi-cursor, plugin range edits.
- **History**: reversible grouped edits; persistent undo snapshots (atomic `.json.tmp` → `.json`).
- **Syntax**: stateful, dependency-free lexer carrying block-comment/multi-line-string state across lines; curated + Helix-generated language data.
- **Fuzzy matching**: subsequence scorer used by file finder and pickers.

## License

MIT
