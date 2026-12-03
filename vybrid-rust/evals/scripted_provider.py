#!/usr/bin/env python3
"""OpenAI-compatible stand-in provider that replays each fixture's reference solution.

It lets `run_bench.py` drive the real `vybrid` binary with no network and no
API key, to check the whole pipeline: headless run, gates, verifier process,
run report and grading. It measures nothing about a model. The "implementer"
writes the solution files (or nothing, with `--mode noop`) and the "verifier"
always answers PASS. Every reply reports the same made-up token usage.

    python3 evals/scripted_provider.py --port 8765 &
    VYBRID_LLM_PROVIDER=lmstudio LM_STUDIO_BASE_URL=http://127.0.0.1:8765/v1 \\
    LM_STUDIO_MODEL=scripted python3 evals/run_bench.py --vybrid target/debug/vybrid --ut
"""

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

VERIFIER_PROMPT_START = "You are Vybrid's independent verifier"
USAGE = {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100}


def load_solutions(fixtures: Path) -> list[tuple[str, list[tuple[str, str]]]]:
    """Each fixture's task text and its solution files as (relative path, content)."""
    solutions = []
    for fixture in sorted(path for path in fixtures.iterdir() if (path / "task.md").is_file()):
        root = fixture / "solution"
        files = [
            (path.relative_to(root).as_posix(), path.read_text())
            for path in sorted(root.rglob("*"))
            if path.is_file()
        ]
        solutions.append(((fixture / "task.md").read_text().strip(), files))
    return solutions


def reply_for(request: dict, solutions: list, mode: str) -> dict:
    """The assistant delta for this request: text, or one `create_file` call."""
    messages = request.get("messages", [])
    if str(messages[0].get("content", "")).startswith(VERIFIER_PROMPT_START):
        return {"content": "VERDICT: PASS\nSUMMARY: Scripted verifier; nothing was reviewed."}
    if mode == "noop":
        return {"content": "No changes were made."}
    asked = "\n".join(str(m.get("content", "")) for m in messages if m.get("role") == "user")
    files = next((files for task, files in solutions if task in asked), None)
    if files is None:
        return {"content": "This task matches no fixture."}
    written = sum(message.get("role") == "tool" for message in messages)
    if written >= len(files):
        return {"content": "Applied the reference solution."}
    path, content = files[written]
    return {
        "tool_calls": [
            {
                "index": 0,
                "id": f"call_{written}",
                "type": "function",
                "function": {
                    "name": "create_file",
                    "arguments": json.dumps({"path": path, "content": content}),
                },
            }
        ]
    }


def make_handler(solutions: list, mode: str) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", 0))
            delta = reply_for(json.loads(self.rfile.read(length)), solutions, mode)
            finish = "tool_calls" if "tool_calls" in delta else "stop"
            chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            body = (
                f"data: {json.dumps(chunk)}\n\n"
                f"data: {json.dumps({'choices': [], 'usage': USAGE})}\n\n"
                "data: [DONE]\n\n"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args: object) -> None:
            pass

    return Handler


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--mode", choices=["solve", "noop"], default="solve")
    parser.add_argument(
        "--fixtures", type=Path, default=Path(__file__).resolve().parent / "fixtures"
    )
    args = parser.parse_args()
    server = ThreadingHTTPServer(
        ("127.0.0.1", args.port), make_handler(load_solutions(args.fixtures), args.mode)
    )
    print(f"scripted provider ({args.mode}) on http://127.0.0.1:{args.port}/v1", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
