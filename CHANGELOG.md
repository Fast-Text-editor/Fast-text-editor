# Changelog

All notable changes to Fast Text are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.9.7] - 2026-12-25

### Added

- **Version-control layer**: a new `fast-text-vcs` crate puts Git and Jujutsu behind a `VcsProvider` trait and auto-detects a repository (`.jj` wins over `.git` in colocated checkouts). Providers are data-driven CLIs, so the editor inherits the user's credentials and config.
- **In-memory gutter marks**: the committed baseline is fetched once per file (HEAD for Git, `@-` for jj) and diffed against the buffer on edits, instead of shelling out on every keystroke. Explorer badges and `+added ~modified -deleted` status counts come from the same provider.
- **VCS commands**: status, log, next/previous hunk, revert hunk (one undo step) and commit, in the command palette.

### Changed

- **Workspace symbols** moved from `Alt+S` to `Alt+Shift+O`, leaving `Alt+S` free for the bundled `Status: refresh` plugin binding.

### Fixed

- **Closing a dirty buffer** now asks for confirmation: the first `Ctrl+W` warns, a second press (with no edits in between) discards, so unsaved work is no longer lost by accident.
- **`fast-text-vcs` tests** now run in CI and set a repository-local Git identity, so they pass on clean machines.
- **Jujutsu rename summaries** keep their directory prefix (`src/{old => new}` becomes `src/new`), and the explorer looks up status badges without canonicalizing every visible path on each frame.
- **Find in files** passes `--no-require-git` to ripgrep, so `.gitignore` is honoured on ripgrep 16 even outside a Git checkout, matching the built-in walker.

## [0.9.6] - 2026-12-17

### Added

- **Rusk runner**: `.rk`/`.rusk` files run with the Rusk interpreter from the Run button or `Ctrl+F5`.
- **More TextWrite**: `str_repeat`, `pad_left`, `pad_right`, `trim_start`, `trim_end`, `capitalize`, `ord`, `chr`, `is_digit`, `is_alpha`, `is_space`, `sum`, `unique`, `flatten`, `zip`, `enumerate`, `clamp`, and dependency-free `json_encode`/`json_decode`.

### Fixed

- **CI annotations**: the annotation step no longer fails the job when there is nothing to annotate, and rustdoc errors are annotated too.
- **Location picker test**: compares canonical paths, so it passes on macOS and Windows where the temporary directory resolves differently.

## [0.9.5] - 2026-12-17

### Added

- **IDE navigation**: a Problems panel (`Ctrl+Shift+M`) listing every diagnostic from every open buffer, find references (`Shift+F12`), go to implementation (`Ctrl+F12`), workspace symbols (`Alt+S`), and *Run tests* / *Build project* commands that detect Cargo, Go, npm, Python, Make and CMake projects.

## [0.9.4] - 2026-12-16

### Added

- **OpenCode integration**: a loopback-only JSON bridge (start it with *OpenCode: bridge start*) lets OpenCode read the live buffer, apply edits as undoable steps and open files through the accompanying `contrib/opencode-plugin/fast-text` plugin (`ft_state`, `ft_edit`, `ft_open`). Requests carry a token from a `0600` discovery file, and file changes are broadcast back to connected clients.
- **OpenCode CLI commands**: *fix selection*, *fix file* and *explain diagnostics* build a prompt from the buffer, language and LSP diagnostics, run `opencode run` in the workspace and print the output in the terminal panel.
- **Live external changes**: open files are checked once a second. Clean buffers reload in place keeping the caret; dirty buffers are flagged instead of overwritten, and `Ctrl+R` takes the disk version on demand.
- **VS Code Dark+ theme**: `vscode-dark` (aliases `vscode`, `vs-code`, `dark+`) reproduces the default VS Code palette.

### Changed

- The local PATH lookup and shell-free program runner moved into the shared `run` module so the debugger and OpenCode integration use the same code.

## [0.9.3] - 2026-12-16

### Added

- **Debugger (DAP)**: a new debug client speaks the Debug Adapter Protocol over stdio or TCP with a background reader and an adapter registry described as data. Nine adapters are built in (`codelldb`, `lldb-dap`, `gdb`, `dlv`, `debugpy`, `js-debug`, `netcoredbg`, `php-debug`, `bash-debug-adapter`) and every field can be overridden from `[debug.<name>]` in `config.toml`. The panel covers threads, call stack, lazy variables, watch expressions (evaluated with the active `frameId`), a Registers scope, and capability-gated disassembly. `F5` starts or continues, `F9` toggles gutter breakpoints, `F10`/`F11` step, `Shift+F11` steps out and `Shift+F5` stops.
- **Run button**: `Ctrl+F5` or the ▶ Run button in the top bar runs the active file with its compiler or interpreter (Rust via cargo/rustc, Python, JS/TS, Go, shell, Ruby, PHP, Perl, Lua, Java, Swift, C/C++) and prints the output in the terminal panel. TextWrite files run in the editor and apply their actions.
- **In-editor diff view**: `Git: Diff file` opens a popup comparing the buffer against the git index (unsaved edits included), with unified and side-by-side layouts, a resizable divider and scrolling.
- **Session restore**: tabs, split layout, active pane, cursors, scroll positions, explorer root and folds reopen where they were left when `ft` starts with no file arguments. Untitled buffers up to 1 MiB are kept inline.
- **Indentation folding**: `Alt+Z` toggles the block at the caret, `Alt+Shift+Z` folds all, `Alt+Shift+X` unfolds all, with gutter markers and fold-aware scrolling and caret motion.
- **Plugin permissions**: scripts declare capabilities (`read`, `edit`, `navigate`, `save`, `format`, `theme`, `language`, `status`, `cursor`, `wait`, `commands`, `hooks`) in a leading comment or in an `.ft` manifest `[permissions]` table. Declarations are optional (default: full access), enforced per plugin, and shown in the plugin manager. Denied actions are dropped and reported.
- **E2E, chaos and performance tests**: real `App` keys through ratatui's `TestBackend`, a deterministic 2000-key chaos monkey, and ignored perf smoke tests (50k-line highlighting, 800-file search, 20k-line diff) run by a new CI job.
- **Three new catalog plugins**: merge-conflict resolution, `.env` sorting/quoting, and indentation helpers.

### Changed

- **Keybindings**: `Ctrl+F` now opens the fuzzy file finder, `Ctrl+P` the command palette, `Ctrl+Shift+F` is Find (in the buffer), `Ctrl+Alt+F`/`Alt+F` find in files, and `Alt+K` hovers. `Ctrl+F5` runs the active file.
- **Search**: find-in-files prefers `rg --json` when ripgrep is installed (honouring `.gitignore`), keeping the dependency-free walker as a fallback.
- **Highlighting**: syntax highlighting is now incremental and budgeted per tick, so huge files never block a frame.

### Fixed

- **Cross-platform tests**: canonicalise paths before comparing them with git output (macOS `/private/var`, Windows short names), replace existing files on Windows when saving sessions or installing plugins, and give colliding temporary directories unique names.
- **CI**: failing tests are emitted as check-run annotations, and the test job runs with `--no-fail-fast` so every failure is reported.

## [0.9.2] - 2026-11-30

### Added

- **Game-engine scripting and shading languages**: hand-curated definitions for GDScript, Godot Shader, Luau, GML, Verse, UnrealScript, AngelScript, Squirrel, HLSL, ShaderLab, Yarn, Metal, Cg, CUDA, QuakeC, ZScript, ACS, and Ren'Py, with file-extension and name detection plus language-picker entries. The generated registry already covered Lua, Haxe, Ink, Wren, Teal, GLSL, WGSL, SourcePawn, OpenCL, and Odin.

## [0.9.1] - 2026-11-29

### Fixed

- **Command palette**: enabled `.ft` extensions and plugins that fail to load now appear as palette entries showing the extension path and the first manifest/script parse error, so a bad manifest can be distinguished from a broken script.
- **CI**: fixed rustfmt/clippy failures, a TextWrite string-interpolation parse error in the `surround` plugin, a helper-name collision between `sort_tools` and `status_line`, an integer overflow in `uuid_tools`, and the bundled plugin registry count.

## [0.9.0] - 2026-11-27

### Added

- **`.ft` framework library for TextWrite**: `import "ft"` (also `import ".ft"` / `import "fast-text/ft"`) loads a built-in Fast Text framework module with helpers for commands, keybindings, hooks, editor actions, text transforms, and extension templates.
- **`fast-text-ft` crate**: new framework crate for `.ft` extension packages, including manifest parsing (`ft.toml`), package discovery, main-script resolution, and extension scaffolding.
- **`.ft` extension package support**: the TUI plugin manager discovers and loads `.ft` extension package directories alongside `.rhai` and `.tw` scripts; `.ft` script files are supported as TextWrite-compatible scripts.
- **12 new first-party TextWrite plugins**: `line_tools`, `surround`, `uuid_tools`, `line_endings`, `html_tools`, `case_tools`, `markdown_links`, `sort_tools`, `whitespace_tools`, `frontmatter`, `unicode_tools`, and `text_wrap`.

### Changed

- **TUI keyboard handling**: enables terminal keyboard enhancement flags when supported, restores terminal state on panic, and coalesces pending input events to reduce lag.
- **Command palette fallback**: `Ctrl+Shift+P` also opens the command palette alongside `Ctrl+Shift+C`.

## [0.8.0] - 2026-11-26

### Added

- **Git integration (TUI)**: the status bar shows the current Git branch, the
  gutter shows diff markers for added/modified/deleted lines, and the command
  palette includes basic Git commands (`Git: Refresh`, `Git: Status`,
  `Git: Diff file`).
- **Focus mode**: `Toggle focus mode` hides distracting panels (sidebar, tabs,
  console) for a cleaner writing/editing view.
- **Spell check**: `Toggle spell check` underlines misspelled words in prose
  files (Plain/Markdown) using a built-in common-word dictionary.

## [0.7.2] - 2026-11-23

### Changed

- **Command palette keybinding**: the default command palette shortcut is now
  `Ctrl+Shift+C` (was `Ctrl+Shift+P`), with `Ctrl+P` kept for the fuzzy file
  finder.

### Fixed

- **Buffer/pane display mismatch**: opening a file, creating a new buffer, or
  switching tabs now updates the focused pane so the displayed content matches
  the selected file/tab instead of showing stale content from the previous
  buffer.

## [0.7.1] - 2026-11-21

### Fixed

- **Command palette keybinding**: Ctrl+Shift+C now reliably opens the command
  palette in the TUI, including terminals that report uppercase `P`, while
  Ctrl+P continues to open the file finder.
- **Paste/clipboard in TUI**: added bracketed paste handling and system
  clipboard integration (`arboard`) so copy/cut/paste work with external text,
  not just the editor's internal register.

## [0.7.0] - 2026-11-21

### Added

- **Rusk syntax highlighting**: `.rk` files are now recognized as Rusk and get
  built-in highlighting for Rusk keywords, types, constants, `#` comments, and
  string escapes through the shared `fast-text-syntax` highlighter.
- **Gojo built-in theme**: a new dark `gojo` theme inspired by Gojo Satoru,
  available across the TUI, GUI, and shared theme schema.

## [0.6.0] - 2026-11-20

### Added

- **Six new first-party TextWrite plugins**, bringing the catalog to 32:
  `lorem` (placeholder text), `slugify` (URL slugs and filename-safe text),
  `escape` (JSON/string escape, unescape and quoting), `extract` (emails,
  URLs, numbers and unique lines), `number-base` (decimal/hex/binary
  conversion and increment/decrement), and `checklist` (toggle checkboxes,
  bullets, and indent/outdent lines).
- **Updater progress bar**: update checks/downloads now report staged progress,
  and the TUI and GUI update dialogs render a visual progress bar while an
  update is being downloaded, unpacked, and installed.
- **Configurable console shell per OS**: `config.toml` gains a `[console]`
  section (`windows`, `linux`, `macos`) to choose which shell the terminal
  panel (`Alt+C`) launches. Windows can select the default shell, Command
  Prompt (`cmd`), Windows PowerShell, or PowerShell 7 (`pwsh`); macOS and
  Linux can select the default `$SHELL` or common shells. Command palette
  actions let you pick the console shell for the current platform and persist
  the choice to the config file.
- **Config access from the command palette**: the config file can be opened
  directly from the command palette (`Open config file`), and the config
  template documents console shell and keybinding options.

### Changed

- The welcome buffer uses shorter lines and the help overlay wraps/adapts
  better so key hints remain readable in narrow terminals.

## [0.5.1] - 2026-11-19

### Added

- **A real terminal emulator** behind `Alt+C`: the console now attaches a
  persistent shell through a pseudo-terminal (`portable-pty`) and renders its
  ANSI output with a small `vte`-driven character grid. Colours, cursor keys,
  readline, and full-screen programs such as `vim` and `htop` work; the panel
  follows window resizes. A scrollbar on the panel's right edge shows where you
  are in 2000 lines of history; `Ctrl+Up/Down` (or `Ctrl+PageUp/PageDown`), the
  mouse wheel, and clicking the scrollbar all browse it. The old line editor
  remains as a fallback when no PTY is available, and no process is spawned in
  tests.
- **One SVG logo** (`assets/fast-text-logo.svg`) used by both the README and
  the native GUI window icon. The GUI rasterizes the SVG at startup with
  `resvg`, so there is no second, drifting copy of the artwork.
- **`ft --gui` / `fast-text --gui`** launches the native desktop frontend from
  the TUI CLI, forwarding file arguments to `fast-text-gui`.

### Fixed

- Persistent undo now records and compares **canonical paths**. A document
  opened through a symlink or macOS's `/var` alias restores its history
  reliably on macOS and Windows; the restored document also keeps its path.
- The welcome buffer uses short lines so it stays readable in narrow terminals.
- CI retries Ubuntu `apt` setup three times to absorb transient mirror drops.

## [0.5.0] - 2026-11-19

### Added

- **One shared theme schema** (`fast-text-theme`): ten built-in TOML palettes —
  `dark`, `light`, `one-dark`, `monokai`, `dracula`, `nord`, `gruvbox`,
  `tokyo-night`, `solarized-dark`, `solarized-light` — read by the TUI, GUI and
  WASM frontends. Colors accept `#RRGGBB`, `0xRRGGBB` and `#RGB`; missing keys
  fall back to `dark`, unknown keys warn instead of failing. User themes in
  `~/.config/fast-text/themes/*.toml` extend the list, and the web build exposes
  `themeCss()` / `themeColors()`.
- **One shared keymap** (`fast-text-plugin::keymap`): the terminal, desktop and
  web frontends resolve keys through the same `EditorCommand` table, with `Cmd`
  / `Super` translated to `Ctrl` on macOS. `Ctrl+P` opens a fuzzy file finder,
  `Ctrl+Shift+C` the command palette, `F3` / `Shift+F3` find next / previous,
  and `Alt+T` cycles themes.
- **Persistent undo**: `fast-text-core` serialises up to 200 transactions per
  absolute path into the cache directory (FNV-1a keyed) and writes them
  atomically, so undo survives a restart. `Document` also gained `snapshot`,
  `restore`, `mark_dirty`, `replace_range` and multi-cursor support.
- **Nested split panes**: `ft -O file1 file2` (or `--split`) opens files as
  panes instead of tabs. `PaneLayout` is a binary tree over editor indices;
  the palette offers *Split pane right/down*, *Focus next/previous* and *Close
  pane*, with `Ctrl` + arrows moving focus when more than one pane exists.
- **Script hooks and a richer bridge**: `on_buffer_open()` and
  `on_buffer_save()` run for all loaded scripts, with recursion guards.
  `EditorAction::SetStatus`, `set_status()` and `clear_status()` let a script
  own the right-hand status line; transient messages still take precedence.
  The palette can restore the default status line.
- **Plugin registry**: an embedded index of 26 entries, user overrides in
  `~/.config/fast-text/registry.json`, and `ft plugin list|search|install|remove|help`
  plus the `ft install NAME... [--force]` shorthand. Bundled plugins install
  offline; only non-bundled entries fetch their source.
- **Vim layer** (TUI): `Alt+V` or `[editor] vim = true` toggles Normal, Insert,
  Visual and Visual-line modes with motions, `d`/`y`/`c` operators, `v`/`V`
  selections and a status-line mode label. A bare `:` in Normal mode, or
  `Alt+:` from anywhere, opens a `:` command bar with `:w`, `:q`, `:q!`, `:wq`,
  `:e`, `:theme`, `:set`, `:help` and `:ls`.
- **True mouse editing** (TUI): click to place the caret, drag or `Shift`-click
  to select, and scroll with the wheel; free scrolling is independent of the
  caret.
- **Inline floating diagnostics**: when enabled (default), LSP messages appear
  on a row under each affected line as `↳ severity: message`. `:set diagnostics`
  / `:set nodiagnostics` toggles them at runtime.
- **LSP install consent**: missing-server hints for Rust, JavaScript,
  TypeScript, Python, Shell, Go and Ruby appear in a dialog with the exact
  package-manager command and documentation link. Nothing is spawned until the
  user accepts; declines and failures are remembered, and *Retry language
  server* re-probes `PATH`.
- **Eight new first-party TextWrite scripts**, bringing the catalog to 26:
  **Smart brackets** (`brackets.tw`), **Markdown preview**
  (`markdown_preview.tw`), **Status formats** (`status_line.tw`), **Linked TOC**
  (`toc.tw`), **Brace formatter** (`brace_format.tw`), **SQL casing**
  (`sql_case.tw`), **Markdown tables** (`markdown_tables.tw`) and **Log
  summary** (`log_summary.tw`). Each ships with behavior tests and a registry
  entry.
- **`docs/scripting.md`**: a dedicated guide to the `ScriptHost` bridge —
  context globals, queued actions, `selected_text` and selection replacement,
  every host function, commands/keys/hooks, themes, the status line, error
  channels, imports, automations and language gotchas.
- **Showcase GIFs** in `assets/` generated locally, plus a reworked README with
  a workspace tree, current key table, config sample, registry CLI examples and
  frontend design notes.

### Changed

- The catalog is written entirely in TextWrite and all 26 plugins load together
  in one interpreter; each has a unique prefix to avoid top-level name clashes.
  The plugin-catalog README lists every script.
- Workspace dependencies declare `fast-text-plugin` without Rhai by default;
  the TUI, GUI and `fast-text-textwrite` crates opt into the `rhai` feature so
  the WASM build no longer pulls in Rhai.
- CI continues to enforce `cargo fmt --check` and strict clippy, and runs an
  explicit crate test list that excludes `fast-text-wasm`; tests never touch the
  network or spawn processes. Release archives are version-less
  `fast-text-<target>.tar.gz` (`.zip` on Windows) for five standard triples.

### Fixed

- `Ctrl` + arrows no longer override word motion in a single-pane layout; they
  only move pane focus when a split is present.
- The help overlay and welcome buffer now distinguish `Ctrl+P` (fuzzy file
  finder) from `Ctrl+Shift+C` (command palette), and document the `:` command
  bar and Vim toggle.
- Closing a pane collapses its split and restores a single buffer cleanly;
  removing a leaf from a layout shifts later editor indices.

## [0.4.0] - 2026-10-23

### Added

- **Terminal panel** (TUI): `Alt+C` now opens a real working terminal prompt.
  It keeps a working directory with a Kali-style two-line prompt,
  `┌──(user㉿host)-[~/dir]` / `└─$`, so `cd` persists: every command starts in
  the directory the previous one ended in, and the prompt follows along. `↑`/`↓`
  walk the command history, `Ctrl+W` deletes a word, `Ctrl+U` clears the line,
  `Ctrl+L` clears the scrollback, and the terminal cursor sits at the end of the
  input. Each command still runs with `sh -c` (variables and aliases do not
  persist); output stays text-only and is capped at 1000 lines. If the tracked
  directory disappears, the panel falls back to `$HOME` and says so.
- **Six new catalog plugins**, written in TextWrite, bringing the catalog to
  eighteen: **Box drawing** (`boxes.tw`, single/rounded/double/heavy frames),
  **Align** (`align.tw`, line up on `=`, `:`, `=>` or `|`), **Ciphers**
  (`cipher.tw`, ROT13 and Atbash), **TODO report** (`todo_report.tw`, grouped
  markers with line numbers), **Wrap** (`wrap.tw`, reflow to 72/80 columns or
  unwrap paragraphs) and **Path tools** (`path_tools.tw`, separators, base
  names, directories, quoting).
- Console tests for prompt shortening, the shell's cwd sentinel, history
  navigation, the `Ctrl+W`/`Ctrl+U`/`Ctrl+L` shortcuts and prompt rendering,
  plus behavior tests for every new catalog plugin (ROT13 output, box padding,
  alignment, wrapping, TODO line numbers and path handling).
- **Termux/Android support** in `install.sh`: it detects Termux and builds from
  source instead of downloading a glibc Linux archive, which installs but
  cannot execute on Android's bionic libc. The installer also falls back to
  `~/.cache` when `/tmp` does not exist, as on Android. CI covers both paths.

### Changed

- The `Alt+C` panel is now titled **Terminal** (help text, README and welcome
  buffer updated); its scrollback is rendered without soft wrapping so the
  prompt always stays on the last two rows.

## [0.3.0] - 2026-10-20

### Added

- **Top bar** (TUI): a nano-style bar across the top of the window showing
  `fast-text v<version>` in the accent colour, so the running build is always
  visible.
- **Console panel** (TUI): `Alt+C` toggles a VS Code-style console at the
  bottom of the window. Type any command and press `Enter` to run it with
  `sh -c`; stdout, stderr and a non-zero exit code are captured under the
  prompt and up to 1000 lines are kept. `Esc` or `Alt+C` closes it; the panel
  takes keys from the editor only while it is open, and every modal (update
  dialog, help, plugin manager, picker, prompt) still outranks it.
  (The old `Alt+C` *toggle comment* binding moved — commenting stays on
  `Ctrl+/`.)
- **New file / new folder in the explorer** (TUI): with the folder explorer
  open, `n` starts an inline prompt for a **new file** and `N` for a **new
  folder** next to the highlighted row. Names must be a single path component
  (no `/`, no `.`/`..`), existing names are rejected with an error, and a file
  created this way opens immediately. `Esc` cancels.
- **Six new catalog plugins**, written in TextWrite and bundled with the
  editor alongside the first six — the plugin manager's *Available* tab now
  lists twelve: **Comments** (`comments.tw`), **CSV tools** (`csv_tools.tw`),
  **Markdown extras** (`markdown_extras.tw`), **Date converter**
  (`date_time.tw`), **Identifier cases** (`identifier_case.tw`) and **Word
  frequency** (`word_frequency.tw`).
- Installer CI coverage for the fixes below: git-less/cargo-less dry runs for
  both installers, pinned-version records, GUI retention on pinned updates and
  uninstall cleanup.

### Fixed

- `install.sh`: `Ctrl-C` during an install cleaned up the temp directory but
  did **not** stop the script — the traps now exit (`130`/`143`) and leave the
  cleanup to `EXIT`.
- `install.sh`: `--dry-run` demanded `git`, `cargo` and a real checkout before
  reaching its own dry-run guard, so it died on exactly the machines it is for;
  it now prints the whole plan instead.
- `install.sh`: a pinned `--version vX.Y.Z` install whose binary probe failed
  recorded the *newest* release, so a later `--check`/`--update` wrongly said
  "up to date"; it now records the version it installed.
- `install.sh`: `--uninstall` left behind an `installed-version` file that
  older manifests never listed, plus the emptied `share/fast-text` directory.
- `install.ps1`: `-DryRun` from a non-checkout actually **cloned the repo**
  (and required `git`/`cargo`); the clone, the tool checks and the checkout
  checks are now skipped under `-DryRun`.
- `install.ps1`: `-Update -Version vX.Y.Z` silently dropped a previously
  installed GUI app that `install.sh` kept — it now consults the manifest like
  the shell installer does.
- `install.ps1`: `-Version` could never be seen by `Write-VersionFile` — the
  local `$version = $null` wiped the script's `$Version` parameter (PowerShell
  names are case-insensitive), so pinned installs recorded the wrong version.

## [0.2.0] - 2026-10-18

### Added

- **Named themes** (core + TUI + GUI): ten palettes ship with the editor —
  `dark`, `light`, `one-dark`, `monokai`, `dracula`, `nord`, `gruvbox`,
  `tokyo-night`, `solarized-dark` and `solarized-light`. Pick one from the
  command palette (*Theme: Monokai*, …), flip between dark and light with
  `Ctrl+T`, or set it in `config.toml` with `theme = "monokai"`. Themes are
  selectable from the manager's catalog too, and scripts can define their own
  with `define_theme(name, colors)` (a map of `0xRRGGBB` colors, missing keys
  fall back to the dark palette) and switch with `set_theme(name)`. The active
  theme name and the full buffer are exposed to scripts as the `theme` and
  `document_text` globals in both Rhai and TextWrite.
- **Installable first-party plugin catalog** (TUI): the plugin manager gains an
  **Available** tab listing six plugins written in TextWrite and compiled into
  the editor — **Theme pack**, **Case and lines**, **Statistics**,
  **Markdown pro**, **Whitespace** and **Snippets**. Highlight one and press
  `Enter` to install it for real: the source is written into the user plugin
  directory and loaded immediately, where it appears under *Installed* like any
  other plugin and can be edited, disabled or deleted afterwards. No network
  access is required. The sources live under
  `crates/fast-text-tui/plugin-catalog/`.
- **Editing ergonomics** (TUI): auto-closing pairs, auto-indent with block
  expansion, `Ctrl+/` toggle comment, `Ctrl+Shift+D` duplicate line,
  `Ctrl+Shift+K` delete line, `Alt+Up`/`Alt+Down` move line, and a
  bracket-match highlight.
- **Multiple cursors** (core + TUI): `Ctrl+D` selects the next occurrence,
  `Alt+Shift+Up`/`Alt+Shift+Down` add a caret above/below, and edits apply to
  every caret as one undoable transaction.
- **Macros** (TUI): `F6` records, `F7` replays, and named macros can be saved
  and bound through the command palette.
- **Find in files** (TUI): a `Ctrl+Shift+F` project search with a filterable
  results picker that jumps to the hit.
- **Language-server commands** (TUI + `fast-text-lsp`): rename, format, code
  actions and document symbols, all applied through workspace edits.
- **More example plugins**: `text_tools.tw`, `markdown.tw`, and `notes.tw`.
- **TextWrite example suite**: `crates/textwrite/examples/` now has a runnable
  program for every area of the language — `basics`, `operators`, `strings`,
  `lists`, `maps`, `control_flow`, `functions`, `math_and_types`, `errors`,
  `modules` (with the `units` module), file I/O, and a `cookbook` of nine small
  complete programs. `tests/language.rs` runs them all, and the language
  reference lists them in reading order.
- **Update notifications** (`fast-text-update`, TUI + GUI): at startup the
  editor asks GitHub for the newest release, throttled to once a day and
  silent when offline, and offers a window naming the version with **Yes,
  update** / **Not now**. Accepting downloads the archive, swaps the
  executables in place and offers a restart. `Alt+U` (or *Check for updates*
  in the palette, or **Help → Check for updates** in the desktop app) checks
  on demand; the running version is shown in the status bar. Controls:
  `[editor] check_updates` and `FAST_TEXT_UPDATE_CHECK=0`.
- **Installer update support**: `install.sh --check` / `--update` and
  `install.ps1 -Check` / `-Update` compare the recorded installation with the
  newest release, and the installed version is kept in
  `PREFIX/share/fast-text/installed-version`. Simply re-running the installer
  detects the existing copy — including one found on `PATH`, when no
  `--prefix`/`-Prefix` is given — and upgrades it in place, keeping the
  desktop app if it was installed before.

### Fixed

- **`words(text)` builtin** (TextWrite): it was documented and listed among the
  builtins but never implemented, so any script that counted words — including
  the shipped `text_tools.tw` plugin and the new **Statistics** catalog plugin
  — failed at runtime with `unknown builtin \`words\``. It now splits text on
  any run of whitespace and drops empty pieces, like `lines` does for lines.

## [0.1.0]

The first public release.

### Added

- **Engine** (`fast-text-core`): a rope-backed buffer, selections with a sticky
  goal column, transaction-grouped undo/redo, and find/replace.
- **Syntax** (`fast-text-syntax`): a dependency-free, stateful highlighter with
  340+ languages — a hand-curated core plus a registry generated from Helix.
- **Terminal editor** (`fast-text-tui`): the `fast-text` / `ft` binaries, with
  tabs, a Visual-Studio-style folder explorer, a plugin manager, themes, a
  command palette and mouse support.
- **Scripting**: Rhai plugins and the TextWrite language, both driving the same
  `EditorAction` API; live editor automations with timed playback.
- **TextWrite** (`textwrite`): a complete, dependency-free scripting language
  with a REPL, a file runner and `tw eval`.
- **Language servers** (`fast-text-lsp`): diagnostics, completion, hover and
  go-to-definition through a background LSP client, with server commands taken
  from the same Helix-derived table.
- **Frontends**: a native desktop window (`fast-text-gui`) and a WebAssembly
  build with a browser shell (`fast-text-wasm` + `web/`).
- **Configuration**: a hand-written `config.toml` reader with custom
  keybindings, and command-line flags (`--config`, `--help`, `--version`).
- **Installer**: a single self-contained `install.sh` that uses a prebuilt
  release when one exists and otherwise builds from source.
- **Releases**: GitHub Actions builds `fast-text-<target>.tar.gz` for Linux and
  macOS (x86_64 and aarch64) on every `v*` tag.

[Unreleased]: https://github.com/Fast-Text-editor/Fast-text-editor/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/Fast-Text-editor/Fast-text-editor/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Fast-Text-editor/Fast-text-editor/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Fast-Text-editor/Fast-text-editor/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Fast-Text-editor/Fast-text-editor/releases/tag/v0.1.0
