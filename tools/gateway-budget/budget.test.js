import test from "node:test"
import assert from "node:assert/strict"
import { capture, checkContinuations, fit } from "./budget.js"

const model = { providerID: "home-gateway", id: "gemini-4-carbon" }
const draft = () => ({
  model, options: { maxTokens: 1024 }, system: [], tools: {},
  messages: [{ role: "user", content: [{ type: "text", text: "A".repeat(26000) }] }],
})
const catalog = async () => ({ data: [{ ...model, limit: { context: 8192, output: 4096 } }] })

for (const current of [1024, 2203]) {
  test(`restore a compressed prompt from ${current} using the catalog`, async () => {
    const d = draft()
    d.options.maxTokens = current
    capture(d)
    d.messages[0].content[0].text = "PING"
    await fit(d, catalog)
    assert.equal(d.options.maxTokens, 4096)
  })
}

test("fit partial room including tool results, schema and system text", async () => {
  const d = draft()
  capture(d)
  d.messages = [{ content: [{ type: "tool-result", result: {type: "text", value: "x".repeat(16000)} }] }]
  d.tools = { find: {description: "aa", input: {}} }
  d.system = [{text: "x".repeat(2000)}]
  await fit(d, catalog)
  assert.equal(d.options.maxTokens, 8110 - Math.ceil(4502 * 1.15))
})

test("expansion leaves less room", async () => {
  const d = draft()
  d.messages = []
  d.options.maxTokens = 4096
  capture(d)
  d.messages = draft().messages
  await fit(d, catalog)
  assert.equal(d.options.maxTokens, 1024)
})

for (const [name, change] of Object.entries({
  equal: d => { d.options.maxTokens = 1024 },
  lower: d => { d.options.maxTokens = 512 },
  deleted: d => { delete d.options.maxTokens },
  replaced: d => { d.options = {maxTokens: 2048} },
  media: d => { d.messages.push({content: [{type: "media"}]}) },
  opaque: d => { d.messages.push({content: [{type: "compaction"}]}) },
})) {
  test(`preserve ${name}`, async () => {
    const d = draft()
    capture(d)
    d.messages = []
    change(d)
    const expected = {...d.options}
    await fit(d, catalog)
    assert.deepEqual(d.options, expected)
  })
}

test("no rewrite, another provider and missing catalog limits leave budgets alone", async () => {
  for (const kind of ["unchanged", "other", "unknown"]) {
    const d = draft()
    d.messages = []
    if (kind === "other") d.model = { ...model, providerID: "other" }
    capture(d)
    if (kind !== "unchanged") d.messages = [{content: [{type: "text", text: "PING"}]}]
    await fit(d, kind === "unknown" ? async () => ({data: []}) : catalog)
    assert.equal(d.options.maxTokens, 1024)
  }
})

test("three persisted cutoffs stop continuations, real input and completion reset them", async () => {
  const d = draft()
  d.messages[0].content[0].text = "Your last response hit the output token limit (stop reason: length)."
  const cut = { type: "assistant", model, finish: "length" }
  const tool = { ...cut, finish: "tool-calls" }
  const next = {type: "synthetic"}
  await assert.rejects(checkContinuations(d, async () => [cut, tool, cut, tool, cut, next]), /three times/)
  for (const reset of [{type: "user"}, {...cut, finish: "stop"}, {...cut, model: {...model,id:"other"}}]) {
    await checkContinuations(d, async () => [cut, cut, reset, cut, next])
  }
  await checkContinuations(d, async () => [cut, cut, cut, {type: "user"}])
})
