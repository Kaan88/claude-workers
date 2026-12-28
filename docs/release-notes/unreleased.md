Gemini models can see pictures, and GPT models are offered in their faster versions.

- Antigravity models take pictures in messages and tool results. For larger pictures, the model sees one overview first and can zoom in to read details. This saves input tokens when only part of a screenshot matters. The picture viewer keeps client tool names available, and an unreadable picture produces a tool error.
- GPT models with a faster tier are also offered as `-fast` and, where Codex has it, `-ultrafast`, when the name is available. These use more of the Codex plan. A key limited to certain models needs them added to its list.
- GPT models are no longer asked again, with the whole conversation, every 30 seconds while a tool of the client's runs. A slow command, build or subagent now costs one request instead of many. This needs a Codex CLI that knows the setting (0.179.0 does); with an older one runs go on as before and the log says so.
- Update separately hosted Gateway servers to use these changes.
