Gateway sessions now use the history you send after a compaction, even during a tool exchange.

- Claude and Codex sessions restart from the summary and completed tool results. Matching tool rounds keep their process, including when the client omits a call from both the assistant message and the results.
- Send parallel requests with separate session IDs or no session header. A new message without pending results replaces a waiting Claude, Codex or Antigravity run. A session still answering returns a retryable 429 `session_busy`.
- A Gateway session can change between Antigravity and Claude or Codex while a tool call waits. It no longer gets 409 `tool_results_scope_mismatch` until the waiting run times out.
- A request sent right after an answer waits for the finished run's slot instead of getting 429. A run that is ended for a request passes its slot and its place in the key's limit directly to that request.
- A key's limit counts a finished run until its process is gone, so repeated requests can no longer start more processes than the key allows. The next request waits for it.
- A request that waits for room no longer starts after draining begins or public access is switched off, and it follows a key limit changed meanwhile, at once when the limit is raised.
- Without a session, changing the model to Antigravity during a tool call returns 409, as the opposite change already did. Both do so too when the request also changes its tools or adds a new user message.
- A saved Codex or Antigravity conversation stays available when the session's next request, for example with another model, is refused or fails to start. Another session's request that fails to start no longer removes a saved Codex conversation either.
- Claude leaves compaction to the client in session mode. Invalid session headers return 400. A 409 distinguishes incorrect results from results for another account, route or session.
- Antigravity models can read tool results over 10 KiB (10,240 bytes) in full. The gateway hands them over in parts, which the model reads with a tool of the gateway's own, instead of letting the CLI cut out the middle.
- With Antigravity models, a forced tool call (`tool_choice`) followed by `auto` keeps the waiting run, and `max_tokens`, stop sequences and `parallel_tool_calls` may change between requests. Calls of other tools than the one `tool_choice` names count against `--max-rounds`.
- A tool result with an image, which Antigravity models cannot take, no longer leaves a run waiting.
- Update separately hosted Gateway servers to use these changes.
