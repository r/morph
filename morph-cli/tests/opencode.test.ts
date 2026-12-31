// PATH="$PWD/target/debug:$PATH" bun test morph-cli/tests/opencode.test.ts
import { expect, test } from "bun:test"
import { $ } from "bun"
import { mkdtempSync, readFileSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

test("the installed plugin preserves large sessions, structured results and same-length revisions", async () => {
  const directory = mkdtempSync(join(tmpdir(), "morph-opencode-"))
  try {
    await $`morph init --git-init --no-agent-capture`.cwd(directory).quiet()
    await $`morph setup opencode`.cwd(directory).quiet()
    const { MorphRecordPlugin } = await import(join(directory, ".opencode/plugins/morph-record.ts"))
    const text = "Aβ\n".repeat(50000) + "last character 😀"
    const input = { filePath: "demo.rs", content: text }
    const output = { details: [text, false] }
    const error = { detail: text }
    const reply = { type: "text", text }
    const data = [
      { info: { role: "user", id: "q" }, parts: [{ type: "text", text }] },
      { info: { role: "assistant", id: "a", parentID: "q", modelID: "test" }, parts: [
        { type: "tool", tool: "write", callID: "a", state: { status: "completed", input, output } },
        { type: "tool", tool: "bash", callID: "b", state: { status: "error", input: { command: text }, error } },
        { type: "step-finish", tokens: { input: 5 } },
        reply,
      ] },
    ]
    const client = { session: { messages: async () => ({ data }) } }
    const plugin = await MorphRecordPlugin({ $, client, directory })
    const idle = () => plugin.event({ event: { type: "session.idle", properties: { sessionID: "s" } } })
    await Promise.all([idle(), idle()])
    await idle()
    reply.text = text + " edit"
    await idle()
    const runs = readFileSync(join(directory, ".morph/PENDING_SESSIONS"), "utf8").trim().split("\n")
    expect(runs.length).toBe(2)
    for (const [i, hash] of runs.entries()) {
      const run = await $`morph session show ${hash} --json --with-trace`.cwd(directory).json()
      const [user, write, result, bash, failure, usage, assistant] = run.trace_data.events.map((e: any) => e.payload)
      expect(user.text).toBe(text)
      expect(JSON.parse(write.input)).toEqual(input)
      expect(write.new_content).toBe(text)
      expect(result.call_id).toBe("a")
      expect(JSON.parse(result.text)).toEqual(output)
      expect(JSON.parse(bash.input).command).toBe(text)
      expect(failure.call_id).toBe("b")
      expect(JSON.parse(failure.text)).toEqual(error)
      expect(usage.input_tokens).toBe(5)
      expect(assistant.text).toBe(i ? reply.text : text)
    }
    const reopened = await MorphRecordPlugin({ $, client, directory })
    const afterRestart = () => reopened.event({ event: { type: "session.idle", properties: { sessionID: "s" } } })
    await afterRestart()
    expect(readFileSync(join(directory, ".morph/PENDING_SESSIONS"), "utf8").trim().split("\n")).toEqual(runs)
    const edited = await $`morph session show ${runs[1]} --json --with-trace`.cwd(directory).json()
    expect(edited.trace_data.events[1].payload.parent_id).toBe("q")
    expect(edited.environment.parameters.capture.rotated).toBe(true)
    expect(edited.environment.parameters.capture.status).toBe("complete")
    // The SDK resends the full transcript, including an intentionally repeated request.
    data.push({ info: { role: "user", id: "q2" }, parts: [{ type: "text", text }] })
    data.push({ info: { role: "assistant", modelID: "test" }, parts: [{ type: "text", text: "next" }] })
    await afterRestart()
    await afterRestart()
    const later = readFileSync(join(directory, ".morph/PENDING_SESSIONS"), "utf8").trim().split("\n")
    expect(later.length).toBe(3)
    const next = await $`morph session show ${later[2]} --json --with-trace`.cwd(directory).json()
    expect(next.trace_data.events.map((e: any) => e.payload.text)).toEqual([text, "next"])
    expect(next.environment.parameters.previous_run).toBe(later[1])
    expect(next.environment.parameters.source_start).toBe(7)
    expect(next.environment.parameters.source_end).toBe(9)
    expect(next.environment.parameters.turn_id).toBeTruthy()
  } catch (error) {
    console.error(readFileSync(join(directory, ".morph/hooks/logs/opencode-plugin.log"), "utf8"))
    throw error
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
}, 30000)
