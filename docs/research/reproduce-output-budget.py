"""Probe OpenCode's post-hook output budget using a synthetic local provider."""

import json
import os
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import subprocess
import sys
import tempfile
import threading


class Capture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append((data["messages"][-1]["content"], data.get("max_tokens")))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if self.server.loop:
            step = len(self.server.calls)
            finish = "length" if step in (1, 3, 5) else "stop"
            delta = {"role": "assistant", "content": "partial"}
            if step in (2, 4):
                finish = "tool_calls"
                delta = {"role": "assistant", "tool_calls": [{
                    "index": 0, "id": f"call_{step}", "type": "function",
                    "function": {"name": "unavailable_probe", "arguments": "{}"},
                }]}
            chunk = {"id": f"test_{step}", "object": "chat.completion.chunk",
                     "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\ndata: [DONE]\n\n")
            return
        self.wfile.write(
            b'data: {"id":"test","object":"chat.completion.chunk","choices":'
            b'[{"index":0,"delta":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}\n\n'
            b'data: [DONE]\n\n'
        )


def probe(exe, server, length):
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as root:
        base = Path(root)
        env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "SYSTEMROOT", "COMSPEC", "PATHEXT")
               if k in os.environ}
        env.update(dict.fromkeys(
            "HOME USERPROFILE APPDATA LOCALAPPDATA XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME "
            "XDG_STATE_HOME OPENCODE_CONFIG_DIR TMP TEMP TMPDIR".split(), root))
        env.update(OPENCODE_DISABLE_MODELS_FETCH="true", OPENCODE_DISABLE_AUTOUPDATE="true",
                   OPENCODE_DB=str(base / "test.db"), OPENCODE_SERVICE_FILE=str(base / "service.json"))
        plugin = base / "fit-test"
        plugin.mkdir()
        (plugin / "package.json").write_text('{"name":"fit-test","type":"module","main":"index.js"}')
        (plugin / "index.js").write_text("export default {id:'fit-test',async setup(){}}" if server.loop else """
            export default {id: "fit-test", async setup(ctx) {
                await ctx.session.hook("context", d => {
                    d.messages = d.messages.slice(-1)
                    d.messages[0].content = [{type: "text", text: "PING"}]
                })
            }}
        """)
        provider = {
            "name": "Budget probe",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": f"http://127.0.0.1:{server.server_port}/v1", "apiKey": "fake"},
            "compatibility": {"maxTokensField": "max_tokens"},
            "models": {"probe": {"name": "probe", "limit": {"context": 8192, "output": 4096},
                                 "capabilities": {"input": ["text"], "output": ["text"]}}},
        }
        plugins = [plugin.as_uri()]
        if "--gateway-budget" in sys.argv:
            budget = Path(__file__).resolve().parents[2] / "tools" / "gateway-budget"
            plugins = [(budget / "before").as_uri(), *plugins, budget.as_uri()]
        config = {"providers": {"home-gateway": provider}, "compaction": {"auto": False},
                  "plugins": plugins,
                  "permissions": [{"action": "*", "resource": "*", "effect": "deny"}]}
        (base / "opencode.json").write_text(json.dumps(config))
        server.calls = []
        result = subprocess.run([exe, "--standalone", "run", "--title", "budget test", "-m",
                        "home-gateway/probe", "A" * length], env=env, cwd=root,
                       capture_output=True, timeout=45)
        if server.loop:
            print(f"Alternating length/tool calls: {len(server.calls)} requests")
            if len(server.calls) != 5 or b"truncated three times" not in result.stderr + result.stdout:
                raise RuntimeError(result.stderr.decode(errors="replace"))
            return
        result.check_returncode()
        if len(server.calls) != 1 or server.calls[0][0] != "PING" or not server.calls[0][1]:
            raise RuntimeError("Expected one rewritten request with a nonzero max_tokens")
        return server.calls[0][1]


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    with ThreadingHTTPServer(("127.0.0.1", 0), Capture) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            server.loop = False
            limits = []
            for length in (16, 19000, 26000):
                limit = probe(exe, server, length)
                print(f"original={length} final=PING max_tokens={limit}")
                limits.append(limit)
            if "--gateway-budget" in sys.argv:
                server.loop = True
                probe(exe, server, 16)
        finally:
            server.shutdown()
            thread.join()
    if limits != [4096] * 3:
        sys.exit("Regression: the final short prompts did not all receive 4096.")


if __name__ == "__main__":
    main()
