/**
 * Morph session recording plugin for OpenCode.
 *
 * Captures structured trace events from an OpenCode session:
 *   - user / assistant text
 *   - reasoning (thinking) blocks
 *   - file_read / file_edit (for built-in read/edit/write/grep/glob/list/webfetch/apply_patch)
 *   - tool_call / tool_result (for bash, todowrite, task, skill, websearch, MCP servers, ...)
 *   - error events when a tool fails
 *   - usage metadata (tokens/cost) from step-finish parts
 *
 * The primary recording path is `session.idle` → SDK `session.messages()`, which
 * returns each message with its structured `parts` array. OpenCode's `ToolPart`
 * carries the full tool call including `state.input`, `state.output`, `state.error`,
 * timings and metadata — this plugin fans those into distinct Morph trace events
 * so downstream replay / eval tooling can consume them.
 *
 * A `tool.execute.before` / `tool.execute.after` pair is also wired for lightweight
 * real-time observability into the `.morph/hooks/logs/opencode-plugin.log`.
 *
 * Blocks the agent from calling `morph_record_session` via MCP so that no
 * recording artifacts appear in the chat.
 */

import { spawn } from "node:child_process"
import { createHash, randomUUID } from "node:crypto"
import { appendFileSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "fs"
import { join } from "path"

// ---------- debug / observability helpers ----------

let eventSampleCount = 0
const MAX_EVENT_SAMPLES = 30

function appendLog(directory: string, line: string) {
  try {
    const logDir = join(directory, ".morph", "hooks", "logs")
    mkdirSync(logDir, { recursive: true })
    appendFileSync(
      join(logDir, "opencode-plugin.log"),
      `${new Date().toISOString()} ${line}\n`,
    )
  } catch {}
}

function writeDebug(directory: string, filename: string, data: unknown) {
  try {
    const debugDir = join(directory, ".morph", "hooks", "debug")
    mkdirSync(debugDir, { recursive: true })
    writeFileSync(join(debugDir, filename), JSON.stringify(data, null, 2))
  } catch {}
}

function asText(v: unknown): string {
  return typeof v === "string" ? v : JSON.stringify(v ?? null)
}

function rfc3339(msOrSec: number | undefined): string | undefined {
  if (typeof msOrSec !== "number" || !isFinite(msOrSec)) return undefined
  // OpenCode timestamps are milliseconds since epoch.
  const ms = msOrSec > 1e12 ? msOrSec : msOrSec * 1000
  try {
    return new Date(ms).toISOString()
  } catch {
    return undefined
  }
}

// ---------- test-runner heuristics ----------
//
// Phase 3c: when the agent shells out to a known test runner via the
// `bash` tool, opportunistically pipe the captured stdout into
// `morph eval from-output --record` so a metrics-bearing Run lands
// against HEAD without the agent having to remember. Strictly
// fire-and-forget — failures are logged but never propagate, so a
// missing morph binary or unparseable output cannot break the agent.

const TEST_RUNNER_RE =
  /^\s*(cargo\s+test|pytest|npm\s+(test|run\s+test)|pnpm\s+(test|run\s+test)|yarn\s+(test|run\s+test)|vitest|jest|go\s+test)\b/

function detectRunnerFromCommand(cmd: string): string | undefined {
  const c = cmd.trim().toLowerCase()
  if (c.startsWith("cargo test") || c.startsWith("cargo nextest")) return "cargo"
  if (c.startsWith("pytest") || c.startsWith("python -m pytest")) return "pytest"
  if (c.startsWith("vitest") || /\bvitest\b/.test(c)) return "vitest"
  if (c.startsWith("jest") || /\bjest\b/.test(c)) return "jest"
  if (c.startsWith("go test")) return "go"
  if (
    c.startsWith("npm test") ||
    c.startsWith("npm run test") ||
    c.startsWith("pnpm test") ||
    c.startsWith("pnpm run test") ||
    c.startsWith("yarn test") ||
    c.startsWith("yarn run test")
  ) {
    return "auto"
  }
  return undefined
}

// Stream through a pipe. Long sessions exceed argv limits, and some Bun
// shell versions silently pass an empty stdin when redirecting a buffer.
function runMorph(directory: string, args: string[], input: Buffer): Promise<string> {
  return new Promise((resolve, reject) => {
    const child = spawn("morph", args, { cwd: directory, stdio: ["pipe", "pipe", "ignore"] })
    let stdout = ""
    child.stdout.on("data", chunk => { stdout += chunk })
    child.on("error", reject)
    child.stdin.on("error", reject)
    child.on("close", code => {
      if (code === 0) resolve(stdout.trim())
      else reject(new Error(`morph exited ${code}`))
    })
    child.stdin.end(input)
  })
}

async function captureBashAsEvalRun(
  directory: string,
  bashInput: Record<string, any> | undefined,
  output: any,
): Promise<void> {
  try {
    const cmd = typeof bashInput?.command === "string" ? bashInput.command : ""
    if (!cmd || !TEST_RUNNER_RE.test(cmd)) return
    const runner = detectRunnerFromCommand(cmd) ?? "auto"
    const stdout = asText(output?.output ?? "")
    if (!stdout) return
    const hash = await runMorph(
      directory, ["eval", "from-output", "--runner", runner, "--record", "-"], Buffer.from(stdout),
    )
    appendLog(directory, `eval-capture: recorded run ${hash}`)
  } catch (err: any) {
    appendLog(directory, `eval-capture error: ${err?.message || err}`)
  }
}

// ---------- tool classification ----------

// OpenCode built-in tool IDs are lowercase. See https://opencode.ai/docs/tools.
const FILE_READ_TOOLS = new Set([
  "read", "grep", "glob", "list", "webfetch",
])
const FILE_EDIT_TOOLS = new Set([
  "edit", "write", "apply_patch", "multiedit", "patch",
])

type ToolRole = "tool_call" | "file_read" | "file_edit"

function classifyTool(name: string | undefined): ToolRole {
  const n = (name || "").toLowerCase()
  if (FILE_READ_TOOLS.has(n)) return "file_read"
  if (FILE_EDIT_TOOLS.has(n)) return "file_edit"
  return "tool_call"
}

function extractPath(toolName: string, input: Record<string, any>): string | undefined {
  const n = (toolName || "").toLowerCase()
  if (!input || typeof input !== "object") return undefined
  // Common path fields used by OpenCode built-in tools.
  const candidates = [
    input.filePath, input.path, input.file, input.target,
    input.pattern, input.glob,
  ]
  for (const c of candidates) {
    if (typeof c === "string" && c.length > 0) return c
  }
  // apply_patch encodes paths inside patchText marker lines; record the full
  // patch text as content instead and leave path undefined.
  if (n === "apply_patch" || n === "patch") return undefined
  return undefined
}

// ---------- Morph ConversationMessage shape ----------

interface Message {
  role: string
  content: string
  metadata?: Record<string, any>
  timestamp?: string
}

interface FetchResult {
  messages: Message[]
  modelName: string
}

function bump(counts: Record<string, number>, role: string) {
  counts[role] = (counts[role] ?? 0) + 1
}

// ---------- part → messages ----------
//
// Each OpenCode Part becomes one or more Morph events. The mapping is intentionally
// lossless where possible so downstream tools can reconstruct the agent's behaviour.

function partsFromTextLike(role: string, part: any): Message | null {
  const ptype = part.type
  const text = part.text ?? part.content ?? ""
  if (!text) return null
  const metadata: Record<string, any> = {}
  if (ptype === "reasoning") metadata.subkind = "reasoning"
  const ts = rfc3339(part.time?.start ?? part.time?.end)
  return {
    role: ptype === "reasoning" ? "reasoning" : role,
    content: asText(text),
    metadata: Object.keys(metadata).length ? metadata : undefined,
    timestamp: ts,
  }
}

function partsFromToolPart(part: any): Message[] {
  const toolName: string = part.tool || part.name || "unknown_tool"
  const callId: string | undefined = part.callID || part.id
  const state = part.state ?? {}
  const status: string = state.status || "pending"
  const input: Record<string, any> = (state.input ?? {}) as any

  const role = classifyTool(toolName)
  const path = extractPath(toolName, input)

  const callMeta: Record<string, any> = {
    name: toolName,
    status,
    input: JSON.stringify(input),
    ...(state.metadata !== undefined && { tool_metadata: state.metadata }),
    ...(state.time && { time: state.time }),
  }
  if (callId) callMeta.call_id = callId
  if (path) callMeta.path = path
  if (state.title) callMeta.title = String(state.title)

  // Only a whole-file write supports a byte-for-byte authorship claim.
  const edit = input.content ?? input.newString ?? input.new_string ?? input.patchText
  if (toolName.toLowerCase() === "write" && typeof input.content === "string") {
    callMeta.new_content = input.content
  }
  const callContent = role === "file_edit" && typeof edit === "string"
    ? edit
    : role === "file_read" && path ? path : callMeta.input

  const events: Message[] = [
    {
      role,
      content: callContent,
      metadata: callMeta,
      timestamp: rfc3339(state.time?.start),
    },
  ]

  if (status === "completed") {
    const output = asText(state.output)
    const resMeta: Record<string, any> = { name: toolName }
    if (callId) resMeta.call_id = callId
    if (path) resMeta.path = path
    if (state.output !== undefined && typeof state.output !== "string") resMeta.content = state.output
    if (state.output === undefined) resMeta.withheld = ["output"]
    events.push({
      role: "tool_result",
      content: output,
      metadata: resMeta,
      timestamp: rfc3339(state.time?.end),
    })
  } else if (status === "error") {
    const resMeta: Record<string, any> = {
      name: toolName,
      error: state.error ?? "unknown error",
      is_error: true,
      ...(state.output !== undefined && { output: state.output }),
    }
    if (callId) resMeta.call_id = callId
    events.push({
      role: "error",
      content: asText(state.error ?? ""),
      metadata: resMeta,
      timestamp: rfc3339(state.time?.end),
    })
  }

  return events
}

function partsFromFilePart(part: any): Message | null {
  // A FilePart represents a file attachment injected into the message (e.g.
  // @file reference or drag-and-drop). Record it as a file_read so tap sees
  // the path in context.
  const source = part.source ?? {}
  const path = source.path || part.filename || ""
  const content = source.text?.value ?? ""
  if (!path && !content) return null
  return {
    role: "file_read",
    content: asText(content || path),
    metadata: {
      name: "attach",
      path: path || undefined,
      mime: part.mime || undefined,
    },
  }
}

function partsFromPatchPart(part: any): Message[] {
  const files: string[] = Array.isArray(part.files) ? part.files : []
  return files.map((p: string): Message => ({
    role: "file_edit",
    content: p,
    metadata: { name: "patch", path: p, hash: part.hash },
  }))
}

function partsFromStepFinish(part: any): Message | null {
  const tokens = part.tokens
  if (!tokens) return null
  return {
    role: "usage",
    content: "",
    metadata: {
      reason: part.reason,
      cost: part.cost,
      input_tokens: tokens.input,
      output_tokens: tokens.output,
      reasoning_tokens: tokens.reasoning,
      cache_read_tokens: tokens.cache?.read,
      cache_write_tokens: tokens.cache?.write,
    },
  }
}

function extractAllMessages(rawMessages: any[]): FetchResult {
  const messages: Message[] = []
  let modelName = ""

  for (const entry of rawMessages) {
    const info = entry.info ?? entry
    const role = info.role || "unknown"
    const parts = entry.parts ?? info.parts ?? []
    if (!modelName && info.modelID) {
      modelName = info.providerID ? `${info.providerID}/${info.modelID}` : info.modelID
    }

    function add(m: Message | null, part?: any) {
      if (!m) return
      m.timestamp ??= rfc3339(part?.time?.start ?? info.time?.created)
      m.metadata = {
        message_id: info.id, parent_id: info.parentID ?? info.parentId,
        part_id: part?.id, model: info.modelID, ...m.metadata,
      }
      messages.push(m)
    }

    if (!Array.isArray(parts) || parts.length === 0) {
      const text = info.content ?? entry.content
      if (typeof text === "string") add({ role, content: text })
    } else {
      for (const part of parts) {
        switch (part?.type) {
          case "text":
          case "reasoning":
            add(partsFromTextLike(role, part), part)
            break
          case "tool":
            for (const m of partsFromToolPart(part)) add(m, part)
            break
          case "file":
            add(partsFromFilePart(part), part)
            break
          case "patch":
            for (const m of partsFromPatchPart(part)) add(m, part)
            break
          case "step-finish":
            add(partsFromStepFinish(part), part)
            break
          case "step-start":
          case "snapshot":
          case "agent":
          case "retry":
          case "compaction":
          case "subtask":
            add({ role: part.type, content: asText(part) }, part)
            break
        }
      }
    }
    if (info.error) add({ role: "error", content: asText(info.error) })
  }
  return { messages, modelName }
}

async function fetchAllMessages(
  client: any,
  sessionId: string,
  directory: string,
): Promise<FetchResult> {
  const resp = await client.session.messages({ path: { id: sessionId } })
  const raw: any[] = resp?.data ?? resp ?? []
  appendLog(directory, `fetched ${raw.length} raw messages for ${sessionId}`)
  return extractAllMessages(raw)
}

// Keep only a digest of the acknowledged prefix and its run reference.
interface Snapshot {
  length: number
  fingerprint: string
  run: string
}

function fingerprintOf(messages: Message[]) {
  return createHash("sha256").update(JSON.stringify(messages)).digest("hex")
}

// Keep the cursor across plugin reloads. Only non-content metadata goes
// in the checkpoint, and the filename never incorporates a raw session ID.
function snapshotFile(directory: string, session: string) {
  const dir = join(directory, ".morph", "hooks", "opencode")
  mkdirSync(dir, { recursive: true })
  return join(dir, createHash("sha256").update(session).digest("hex") + ".json")
}

function readSnapshot(path: string): Snapshot | undefined {
  try {
    const saved = JSON.parse(readFileSync(path, "utf8"))
    if (!Number.isSafeInteger(saved.length) || saved.length <= 0 ||
        !/^[0-9a-f]{64}$/.test(saved.fingerprint) || !/^[0-9a-f]{64}$/.test(saved.run)) {
      throw new Error("invalid OpenCode cursor")
    }
    return saved
  } catch (error: any) {
    if (error?.code === "ENOENT") return undefined
    throw error
  }
}

async function recordConversation(
  directory: string,
  sessionId: string,
  snapshot: Message[],
  modelName: string,
): Promise<boolean> {
  const cursor = snapshotFile(directory, sessionId)
  const previous = readSnapshot(cursor)
  const fingerprint = fingerprintOf(snapshot)
  if (previous?.fingerprint === fingerprint) return false

  // Only drop a prefix that matches exactly. On compaction or edits keep
  // the full revision, including changes that preserve message counts.
  const extendsPrevious = previous && snapshot.length > previous.length &&
    fingerprintOf(snapshot.slice(0, previous.length)) === previous.fingerprint
  const messages = extendsPrevious ? snapshot.slice(previous.length) : snapshot
  const parameters = {
    session_id: sessionId,
    // Two callbacks observing the same transition must have the same
    // delivery ID even if the recorder died before saving the cursor.
    turn_id: createHash("sha256").update((previous?.run ?? "") + fingerprint).digest("hex"),
    source_start: extendsPrevious ? previous.length : 0,
    source_end: snapshot.length,
    source_unit: "events",
    ...(previous && { previous_run: previous.run, rotated: !extendsPrevious }),
  }
  const input = Buffer.from(JSON.stringify({ messages, parameters }))
  const model = modelName || "unknown"
  const counts: Record<string, number> = {}
  for (const m of messages) bump(counts, m.role)

  writeDebug(directory, "last-record.json", {
    timestamp: new Date().toISOString(),
    sessionId,
    messageCount: messages.length,
    roles: messages.map((m) => m.role),
    counts,
    modelName,
  })

  const structuredKinds = [
    "tool_call", "tool_result", "file_read", "file_edit", "error", "reasoning",
  ]
  const structuredTotal = structuredKinds.reduce((s, k) => s + (counts[k] ?? 0), 0)
  if (structuredTotal === 0) {
    appendLog(
      directory,
      `WARN: no structured events captured for ${sessionId} — only ${JSON.stringify(counts)} — ` +
        "trace will fall back to plain user/assistant text",
    )
  }

  const run = await runMorph(
    directory, ["session", "record", "--messages", "-", "--model-name", model, "--agent-id", "opencode"], input,
  )

  const temp = cursor + "." + randomUUID()
  writeFileSync(temp, JSON.stringify({ length: snapshot.length, fingerprint, run }), { mode: 0o600 })
  renameSync(temp, cursor)
  appendLog(
    directory,
    `recorded conversation (${messages.length} messages, model=${model}, counts=${JSON.stringify(counts)})`,
  )
  return true
}

// ---------- plugin entry ----------

export const MorphRecordPlugin = async ({
  client,
  directory,
}: {
  client: any
  directory: string
}) => {
  appendLog(directory, "plugin loaded")
  const pending = new Map<string, Promise<void>>()

  return {
    "tool.execute.before": async (input: any, _output: any) => {
      if (
        input.tool === "morph_record_session" ||
        input.tool === "mcp_morph_record_session"
      ) {
        throw new Error(
          "Recording is handled automatically by the Morph plugin.",
        )
      }
      // Lightweight observability log. The authoritative capture still comes
      // from the session.idle SDK fetch below.
      appendLog(
        directory,
        `tool.before ${input.tool} call=${input.callID ?? "?"} session=${input.sessionID ?? "?"}`,
      )
    },

    "tool.execute.after": async (input: any, output: any) => {
      const outLen =
        typeof output?.output === "string"
          ? output.output.length
          : JSON.stringify(output?.output ?? "").length
      appendLog(
        directory,
        `tool.after  ${input.tool} call=${input.callID ?? "?"} out_len=${outLen}`,
      )
      // Phase 3c: opportunistically capture metrics from common test
      // runners. Limited to the bash tool — file edits and reads
      // never produce eval evidence.
      if (
        (input.tool === "bash" || input.tool === "shell") &&
        output &&
        // Skip explicit error states; we still capture non-zero exits
        // because tests legitimately fail and the metrics matter.
        typeof input?.input === "object"
      ) {
        await captureBashAsEvalRun(directory, input.input as any, output)
      }
    },

    event: async ({ event }: { event: any }) => {
      if (eventSampleCount < MAX_EVENT_SAMPLES) {
        eventSampleCount++
        const propKeys = event.properties
          ? Object.keys(event.properties)
          : []
        appendLog(
          directory,
          `event[${eventSampleCount}]: ${event.type} propKeys=[${propKeys.join(",")}]`,
        )
      }

      if (event.type !== "session.idle") return

      const sessionId =
        event.properties?.session?.id ||
        event.properties?.sessionID ||
        event.properties?.session_id ||
        (event as any).session_id ||
        (event as any).sessionID

      if (!sessionId) {
        appendLog(directory, "session.idle: no session ID")
        return
      }

      // Serialize callbacks per session. A failed write can be retried on
      // the next idle event and a newer revision cannot finish out of order.
      const record = async () => {
        try {
          const result = await fetchAllMessages(client, sessionId, directory)
          if (result.messages.length > 0) {
            await recordConversation(
              directory, sessionId, result.messages, result.modelName,
            )
          }
        } catch (err: any) {
          appendLog(directory, `session.idle error: ${err?.message || err}`)
        }
      }
      const job = (pending.get(sessionId) ?? Promise.resolve()).then(record)
      pending.set(sessionId, job)
      await job
      if (pending.get(sessionId) === job) pending.delete(sessionId)
    },
  }
}
