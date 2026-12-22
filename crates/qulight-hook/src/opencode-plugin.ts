// Qulight Observability hook plugin for OpenCode.
// Written by `qulight hook install opencode`; remove with `qulight hook uninstall opencode`.
//
// OpenCode plugins run inside OpenCode, so this plugin hands each event to
// `qulight hook opencode` in a background process and never waits for it. A failure to
// start qulight is ignored: tracing must never get in the way of the agent.
//
// The OpenCode v2 plugin API is only partly documented. Event fields are read
// defensively (several spellings, nested `properties`), and every registration is wrapped so
// an API change disables that part of the plugin instead of breaking OpenCode.
import { spawn } from "node:child_process"
import { Plugin } from "@opencode-ai/plugin"

const QULIGHT = "__QULIGHT_BIN__"

function send(payload: Record<string, unknown>): void {
  try {
    const child = spawn(QULIGHT, ["hook", "opencode"], {
      stdio: ["pipe", "ignore", "ignore"],
      windowsHide: true,
    })
    child.on("error", () => {})
    child.stdin?.on("error", () => {})
    child.stdin?.end(JSON.stringify({ ...payload, time_ms: Date.now() }))
    child.unref()
  } catch {
    // ignored on purpose
  }
}

function pick(source: any, ...keys: string[]): unknown {
  for (const key of keys) {
    for (const scope of [source, source?.properties, source?.properties?.info]) {
      const value = scope?.[key]
      if (value !== undefined && value !== null) return value
    }
  }
  return undefined
}

function promptText(event: any): unknown {
  const direct = pick(event, "prompt", "text")
  if (typeof direct === "string") return direct
  const parts = pick(event, "parts")
  if (Array.isArray(parts)) {
    return parts
      .map((part: any) => (typeof part === "string" ? part : part?.text))
      .filter((text: unknown) => typeof text === "string")
      .join("\n")
  }
  return undefined
}

function tool(name: string, event: any, extra: Record<string, unknown> = {}): void {
  send({
    event: name,
    session_id: pick(event, "sessionID", "sessionId"),
    call_id: pick(event, "callID", "callId", "id"),
    tool: pick(event, "tool", "name"),
    args: pick(event, "input", "args"),
    ...extra,
  })
}

async function register(step: () => Promise<unknown>): Promise<void> {
  try {
    await step()
  } catch {
    // this part of the plugin API is not available in this OpenCode version
  }
}

export default Plugin.define({
  id: "qulight.hook",
  async setup(ctx: any) {
    const controller = new AbortController()

    await register(() =>
      ctx.tool.hook("execute.before", (event: any) => {
        tool("tool.execute.before", event)
      }),
    )
    await register(() =>
      ctx.tool.hook("execute.after", (event: any) => {
        tool("tool.execute.after", event, {
          output: pick(event, "output", "result"),
          error: pick(event, "error"),
        })
      }),
    )
    await register(() =>
      ctx.session.hook("prompt", (event: any) => {
        send({
          event: "prompt",
          session_id: pick(event, "sessionID", "sessionId"),
          prompt: promptText(event),
          model: pick(event, "modelID", "model"),
          agent: pick(event, "agent"),
        })
      }),
    )

    void (async () => {
      try {
        for await (const event of ctx.event.subscribe({ signal: controller.signal })) {
          const type = String((event as any)?.type ?? "")
          if (!type.startsWith("session.")) continue
          send({
            event: type,
            session_id: pick(event, "sessionID", "sessionId", "id"),
            error: pick(event, "error"),
          })
        }
      } catch {
        // subscription ended or is not available
      }
    })()

    return () => controller.abort()
  },
})
