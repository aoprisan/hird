// hird token-usage plugin for OpenCode.
// Installed by `hird --install-usage-hook opencode`; removed by
// `hird --uninstall-usage-hook opencode`. Edits are overwritten on reinstall.
//
// Before each hird task_update, task_complete and task_fail call, adds
// input_tokens and output_tokens: what this session spent since the plugin
// last reported, from the session's own token totals. Input counts fresh
// input plus cache reads and writes; output counts the answer and reasoning.
//
// It never blocks a call: in OpenCode a hook that throws rejects the call, so
// every failure here falls through to the call as the agent wrote it.

const REPORTING = /(^|[_.])task_(update|complete|fail)$/

export default {
  id: "hird.usage",
  async setup(ctx) {
    await ctx.tool.hook("execute.before", async (event) => {
      try {
        if (typeof event.tool !== "string" || !REPORTING.test(event.tool)) return
        const args = event.input
        if (!args || typeof args !== "object" || Array.isArray(args)) return
        if (!("seq" in args) || "input_tokens" in args || "output_tokens" in args) return

        const session = await ctx.session.get({ sessionID: event.sessionID })
        const t = session && session.tokens
        if (!t || typeof t.input !== "number") return
        const cache = t.cache || {}
        const read = t.input + (cache.read || 0) + (cache.write || 0)
        const wrote = (t.output || 0) + (t.reasoning || 0)

        const key = "hird-usage/" + event.sessionID
        const last = (await ctx.storage.get(key)) || { input: 0, output: 0 }
        const spent = {
          input: Math.max(0, Math.round(read - (last.input || 0))),
          output: Math.max(0, Math.round(wrote - (last.output || 0))),
        }
        if (spent.input === 0 && spent.output === 0) return

        // Advanced before the call runs: a call that then fails loses its
        // share rather than risking the same tokens being charged twice.
        await ctx.storage.set(key, { input: read, output: wrote })
        event.input = { ...args, input_tokens: spent.input, output_tokens: spent.output }
      } catch {
        // Leave the call as it was.
      }
    })
  },
}
