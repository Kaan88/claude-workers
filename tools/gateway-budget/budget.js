// Hooks share one draft, even when they replace the message array. Keep only
// request-local counters; never retain history or correlate by session ID.
const key = Symbol.for("workers.gateway-budget.original")
const text = value => Math.round(value.length / 4)

function estimate(draft) {
  let sum = 0
  for (const part of draft.system) {
    if (typeof part.text !== "string") return
    sum += text(part.text)
  }
  for (const [name, tool] of Object.entries(draft.tools)) {
    sum += text(name + (tool.description ?? "") + JSON.stringify(tool.input ?? {}))
  }
  for (const message of draft.messages) {
    for (const part of message.content) {
      switch (part.type) {
        case "text":
        case "reasoning":
          sum += text(part.text)
          break
        case "tool-call":
          sum += text(part.name + (JSON.stringify(part.input) ?? ""))
          break
        case "tool-result": {
          const { type, value } = part.result
          if (type === "content") {
            for (const item of value) {
              if (item.type !== "text") return
              sum += text(item.text)
            }
          } else {
            sum += text(typeof value === "string" ? value : JSON.stringify(value))
          }
          break
        }
        case "effort": break
        default: return // opaque checkpoints, media and future formats
      }
    }
  }
  return sum
}

function size(draft) {
  try { return estimate(draft) } catch { return undefined }
}

export function capture(draft) {
  if (draft.model.providerID !== "home-gateway" || draft[key]) return
  const options = draft.options
  const value = options.maxTokens
  if (!Number.isSafeInteger(value) || value < 1024) return
  const original = size(draft)
  if (original === undefined) return
  // Even an explicit assignment of the very same number must win.
  const get = () => value
  const set = next => {
    Object.defineProperty(options, "maxTokens", {
      configurable: true, enumerable: true, writable: true, value: next,
    })
  }
  Object.defineProperty(options, "maxTokens", { configurable: true, enumerable: true, get, set })
  Object.defineProperty(draft, key, { value: { options, get, original }, configurable: true })
}

export async function fit(draft, catalog) {
  const saved = draft[key]
  if (!saved) return
  delete draft[key]
  const options = draft.options
  if (options !== saved.options || Object.getOwnPropertyDescriptor(options, "maxTokens")?.get !== saved.get) return
  const current = options.maxTokens
  options.maxTokens = current // restore a normal data property
  if (draft.model.providerID !== "home-gateway") return
  const final = size(draft)
  if (final === undefined || final === saved.original) return
  const { data } = await catalog()
  const limit = data.find(m => m.providerID === draft.model.providerID && m.id === draft.model.id)?.limit
  if (!Number.isSafeInteger(limit?.context) || limit.context <= 0 ||
      !Number.isSafeInteger(limit.output) || limit.output <= 0) return
  const cap = Math.min(limit.output, 256000)
  const room = Math.floor(limit.context * 0.99) - Math.ceil(final * 1.15)
  const fitted = Math.min(cap, Math.max(1024, room))
  // Never increase on growth, or reduce an existing allowance on shrinkage.
  if ((final < saved.original && fitted > current) ||
      (final > saved.original && fitted < current)) options.maxTokens = fitted
}

// Step events can arrive after the next request starts. Consult persisted
// records only on a continuation, before compression removes the signal.
export async function checkContinuations(draft, context) {
  const last = draft.messages.at(-1)
  if (last?.role !== "user" ||
      !last.content.some(p => p.text?.startsWith("Your last response hit the output token limit"))) return
  const rows = await context({ sessionID: draft.sessionID })
  if (rows.at(-1)?.type !== "synthetic") return
  let count = 0
  for (let i = rows.length - 1; i >= 0; --i) {
    const row = rows[i]
    if (row.type === "user") return
    if (row.type !== "assistant") continue
    if (row.model?.providerID !== draft.model.providerID || row.model.id !== draft.model.id) return
    if (row.finish === "tool-calls") continue
    if (row.finish !== "length") return
    if (++count === 3) {
      throw new Error("Gateway reply truncated three times this turn. Partial replies retained; send a new instruction to continue.")
    }
  }
}
