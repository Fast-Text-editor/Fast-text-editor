# Fast Text × OpenCode

Two ways to use [OpenCode](https://opencode.ai) with Fast Text: a plugin that
lets OpenCode read and edit the live buffer, and CLI commands that ask OpenCode
to fix code while you watch the file change.

## 1. The live bridge

Fast Text hosts a loopback-only JSON bridge. Start it from the command palette
(`Ctrl+P`) with **OpenCode: bridge start**; it writes `bridge.json` beside
`config.toml` with the port and an access token, and removes it on exit or with
**OpenCode: bridge stop**.

Install this plugin in your project:

```sh
mkdir -p .opencode/plugins
cp -r contrib/opencode-plugin/fast-text .opencode/plugins/fast-text
```

OpenCode discovers it on the next reload and exposes three tools:

| Tool | What it does |
| --- | --- |
| `ft_state` | Active file, language, cursor, selection, diagnostics; optionally the whole text |
| `ft_edit` | Replace a character range (one undo step) |
| `ft_open` | Open a file in Fast Text |

Ask OpenCode something like *"read the selection with ft_state and fix the bug
with ft_edit"*. Edits made by OpenCode on disk are also broadcast to connected
clients as `file_changed` events.

The bridge binds `127.0.0.1` only, requires the token, and the discovery file is
owner-readable (`0600`) on Unix.

## 2. CLI commands

With `opencode` on `PATH`, these palette commands run `opencode run` in the
workspace and print the output in the terminal panel:

| Command | What it sends |
| --- | --- |
| **OpenCode: fix selection** | The selected code, language and nearby diagnostics |
| **OpenCode: fix file** | The active file and all of its diagnostics |
| **OpenCode: explain diagnostics** | Asks for an explanation of the diagnostics, then a fix |

OpenCode edits the files directly; Fast Text reloads them as soon as they change
on disk.

## 3. Real-time file changes

Fast Text checks open files once a second:

- A **clean** buffer reloads silently, keeping the caret where it was.
- A **dirty** buffer is never overwritten; the status bar says it changed on
  disk and `Ctrl+R` (or **Reload from disk**) takes the disk version.

This is what makes an OpenCode fix appear in the editor without a restart.

## Protocol

Requests and responses are one JSON object per line:

```json
{"token":"…","id":1,"method":"state","params":{"include_text":true}}
{"id":1,"result":{"file":"/work/a.rs","cursor":12,…}}
{"id":1,"error":"unsupported method `nope`"}
```

Methods: `state`, `buffers`, `open`, `edit`, `insert`, `select`, `goto`,
`save`, `reload`, `message`. Events are pushed as
`{"event":"file_changed","data":{"path":"…","dirty":false}}`.
