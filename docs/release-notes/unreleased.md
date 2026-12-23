Gateway sessions now use the history you send after a compaction, even during a tool exchange.

- Claude and Codex sessions restart from the summary and completed tool results. Matching tool rounds keep their process, including when the client omits a call from both the assistant message and the results.
- Send parallel requests with separate session IDs or no session header. A new message without pending results replaces a waiting Claude, Codex or Antigravity run. A session still answering returns a retryable 429 `session_busy`.
- Claude leaves compaction to the client in session mode. Invalid session headers return 400. A 409 distinguishes incorrect results from results for another account, route or session.
- Antigravity models can read tool results over 10 KiB (10,240 bytes) in full. The gateway hands them over in parts, which the model reads with a tool of the gateway's own, instead of letting the CLI cut out the middle.
- With Antigravity models, a forced tool call (`tool_choice`) followed by `auto` keeps the waiting run, and `max_tokens`, stop sequences and `parallel_tool_calls` may change between requests.
- A tool result with an image, which Antigravity models cannot take, no longer leaves a run waiting.
- Update separately hosted Gateway servers to use these changes.
