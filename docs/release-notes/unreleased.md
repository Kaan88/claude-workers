The Windows app can check for updates, Gemini models can see pictures, and GPT models have faster options.

- Install this version by hand once if you're on 0.8.9 or earlier. After that, the Windows app checks for updates at startup. Use **Settings → About** to check now or turn off startup checks. You choose when to run the installer.
- The app reads its own update manifest from GitHub Releases. Releases no longer publish the old Hub file (`hub.txt`).

- Antigravity models take pictures in messages and tool results. For larger pictures, the model sees one overview first and can zoom in twice to read details. This saves input tokens when only part of a screenshot matters. The picture viewer keeps client tool names available, and an unreadable screenshot no longer changes the result of a client's tool call.
- GPT models with a faster tier are also offered as `-fast` and, where Codex has it, `-ultrafast`, when the name is available. These use more of the Codex plan. A key limited to certain models needs them added to its list.
- GPT models are no longer asked again, with the whole conversation, every 30 seconds while a tool of the client's runs. A slow command, build or subagent now costs one request instead of many. This needs a Codex CLI that knows the setting (0.179.0 does); with an older one runs go on as before and the log says so.
- Update separately hosted Gateway servers to use these changes.
