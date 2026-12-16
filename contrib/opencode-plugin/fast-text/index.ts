// OpenCode plugin: drive the running Fast Text editor.
//
// Fast Text exposes a loopback bridge (start it from the command palette with
// "OpenCode: bridge start"). It publishes `bridge.json` beside `config.toml`
// with the port and a token; this plugin reads that file and forwards tool
// calls as one-line JSON requests.
//
// Install by copying this directory to `.opencode/plugins/fast-text` (or by
// adding the directory to `plugins` in `opencode.jsonc`).

import { Plugin } from "@opencode/plugin"
import { readFile } from "node:fs/promises"
import { connect } from "node:net"
import { homedir } from "node:os"
import { dirname, join } from "node:path"

type Discovery = { port: number; token: string }

/** Locates the bridge document written by Fast Text. */
async function discovery(): Promise<Discovery> {
  const config = process.env.FAST_TEXT_CONFIG
  const path = config
    ? join(dirname(config), "bridge.json")
    : join(homedir(), ".config", "fast-text", "bridge.json")
  try {
    return JSON.parse(await readFile(path, "utf8")) as Discovery
  } catch {
    throw new Error(
      "Fast Text is not running, or its bridge is stopped. Start it with \"OpenCode: bridge start\" in Fast Text's command palette.",
    )
  }
}

/** Sends one request to the bridge and resolves with its `result`. */
async function call(request: { method: string; params?: unknown }): Promise<unknown> {
  const info = await discovery()
  return new Promise((resolve, reject) => {
    const socket = connect({ host: "127.0.0.1", port: info.port })
    let buffer = ""
    socket.setEncoding("utf8")
    socket.setTimeout(5000)
    socket.on("connect", () => {
      socket.write(JSON.stringify({ token: info.token, id: 1, ...request }) + "\n")
    })
    socket.on("data", (chunk: string) => {
      buffer += chunk
      const newline = buffer.indexOf("\n")
      if (newline < 0) return
      const line = buffer.slice(0, newline)
      socket.end()
      try {
        const answer = JSON.parse(line) as { result?: unknown; error?: string }
        if (answer.error) reject(new Error(answer.error))
        else resolve(answer.result)
      } catch (error) {
        reject(error)
      }
    })
    socket.on("timeout", () => {
      socket.destroy()
      reject(new Error("Fast Text did not answer the bridge request"))
    })
    socket.on("error", reject)
  })
}

const result = (value: unknown) => ({
  content: typeof value === "string" ? value : JSON.stringify(value, null, 2),
})

export default Plugin.define({
  id: "fast-text",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.namespace({ name: "ft", description: "Fast Text editor" })

      editor.add({
        name: "state",
        description:
          "Read the active buffer of the running Fast Text editor: file, language, cursor, selection, diagnostics and optionally the full text.",
        input: {
          type: "object",
          properties: {
            include_text: {
              type: "boolean",
              description: "Include the whole buffer text",
            },
          },
          additionalProperties: false,
        },
        options: { namespace: "ft", codemode: true },
        execute: async (input) =>
          result(await call({ method: "state", params: input ?? {} })),
      })

      editor.add({
        name: "edit",
        description:
          "Replace a character range in the active Fast Text buffer. start/end are character offsets (end exclusive); the edit is one undo step the user can revert.",
        input: {
          type: "object",
          properties: {
            start: { type: "number", description: "First character to replace" },
            end: { type: "number", description: "Character after the range" },
            text: { type: "string", description: "Replacement text" },
          },
          required: ["start", "end", "text"],
          additionalProperties: false,
        },
        options: { namespace: "ft", codemode: true },
        execute: async (input) => result(await call({ method: "edit", params: input })),
      })

      editor.add({
        name: "open",
        description: "Open a file in the running Fast Text editor.",
        input: {
          type: "object",
          properties: { path: { type: "string" } },
          required: ["path"],
          additionalProperties: false,
        },
        options: { namespace: "ft", codemode: true },
        execute: async (input) => result(await call({ method: "open", params: input })),
      })
    })
  },
})
