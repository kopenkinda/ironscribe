#!/usr/bin/env python3
"""Verify the playtest CLI against a loopback-only OpenAI-compatible fixture."""

from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import sys
import tempfile
from threading import Thread
import unittest
from unittest.mock import patch

PLAYTEST = Path(__file__).with_name("playtest.py")


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.endswith("/images/generations"):
            self.server.images_generated = getattr(self.server, "images_generated", 0) + 1
            tiny_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
            body = json.dumps({"data": [{"b64_json": tiny_png_b64}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        tools = {item["function"]["name"] for item in request.get("tools", [])}
        last = request["messages"][-1]
        message = {"role": "assistant", "content": "Герои идут дальше. <script>test</script>"}
        call = None
        if self.headers.get("Authorization") == "Bearer reject-fixture":
            body = json.dumps({"error": {"message": f"Fixture отклонила запрос: {self.headers.get('Authorization')}"}}).encode()
            self.send_response(401)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if last["role"] == "tool":
            pass
        elif "answer_question" in tools and ("?" in last["content"] or "propose_stakes" not in tools):
            self.server.story = deque([
                ("advance_scene", {"to": "west-arch"}), ("advance_scene", {"to": "finale"}),
                ("finish_campaign", {"outcome": "victory", "summary": "Партия победила."}),
                ("advance_scene", {"to": "act2-finale"}),
                ("finish_campaign", {"outcome": "victory", "summary": "Партия победила."}),
                ("advance_scene", {"to": "act3-finale"}),
                ("finish_campaign", {"outcome": "victory", "summary": "Партия победила."}),
            ])
            call = ("answer_question", {"answer": "У двери видны следы."})
        elif "propose_stakes" in tools:
            call = ("propose_stakes", {"understood_intent": "Продвинуться", "dc": None,
                                       "failure_cost": "", "safe_fallback": ""})
        elif "advance_scene" in tools:
            call = self.server.story.popleft()
        if call:
            name, args = call
            message = {"role": "assistant", "content": None, "tool_calls": [
                {"id": "test-call", "type": "function",
                 "function": {"name": name, "arguments": json.dumps(args)}},
            ]}
        body = json.dumps({"choices": [{"message": message, "finish_reason": "stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class PlaytestCli(unittest.TestCase):
    def test_campaigns_and_reports(self):
        smoke = Path(__file__).with_name("smoke-llm.sh").read_text(encoding="utf-8")
        self.assertIn("python3", smoke)
        main = runpy.run_path(str(PLAYTEST))["main"]
        namespace = main.__globals__
        driver = namespace["build_driver"]()
        with tempfile.TemporaryDirectory() as temporary, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            settings = {"LLM_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1", "LLM_API_KEY": "fixture",
                        "LLM_MODEL_DM": "fixture-model", "LLM_MODEL_IMAGE": "fixture-image",
                        "LLM_ALLOW_PRIVATE_URLS": "true"}
            args = ["--campaign", "oneshot,evening,saga", "--players", "3",
                    "--resolve", "deadline", "--window", "15m", "--timeout", "45"]
            try:
                with patch.dict(namespace, ROOT=Path(temporary), local_settings=lambda: settings,
                                build_driver=lambda: driver), patch.object(sys, "argv", [str(PLAYTEST), *args]):
                    self.assertEqual(main(), 0)
                batch, = (Path(temporary) / ".dev-data/playtests").iterdir()
                (batch / "index.html").unlink()
                with patch.object(sys, "argv", [str(PLAYTEST), "--render", str(batch)]):
                    self.assertEqual(main(), 0)
                self.assertTrue((batch / "index.html").is_file())
                for mode, acts in namespace["CAMPAIGNS"].items():
                    folder = batch / mode
                    run = json.loads((folder / "run.json").read_text(encoding="utf-8"))
                    finish, = (entry for entry in run["entries"] if entry["kind"] == "finish")
                    self.assertEqual((finish["outcome"], finish["act"]), ("victory", acts))
                    next_acts = [entry["next_act"] for entry in run["entries"]
                                 if entry["kind"] == "resolution" and entry.get("next_act")]
                    self.assertEqual(next_acts, list(range(2, acts + 1)))
                    html = (folder / "report.html").read_text(encoding="utf-8")
                    self.assertIn("&lt;script&gt;", html)
                    self.assertNotIn("<script>", html)
                    markdown = (folder / "report.md").read_text(encoding="utf-8")
                    self.assertIn("&lt;script&gt;", markdown)
                    self.assertNotIn("<script>", markdown)
                    self.assertTrue((folder / "assets/tavern.png").read_bytes().startswith(b"\x89PNG"))
                    covers = sorted((folder / "assets").glob("cover-*.png"))
                    self.assertGreaterEqual(len(covers), 1)
                    self.assertLessEqual(len(covers), 4)
                    for cover in covers:
                        self.assertTrue(cover.read_bytes().startswith(b"\x89PNG"))
                run_mode = namespace["run_mode"]

                def reject_first(driver, folder, args, mode, credentials):
                    if mode == "oneshot":
                        credentials = {**credentials, "LLM_API_KEY": "reject-fixture"}
                    return run_mode(driver, folder, args, mode, credentials)

                with patch.dict(namespace, ROOT=Path(temporary), local_settings=lambda: settings,
                                build_driver=lambda: driver, run_mode=reject_first), patch.object(
                                    sys, "argv", [str(PLAYTEST), "--campaign", "oneshot,evening", "--timeout", "45"]
                                ):
                    self.assertEqual(main(), 1)
                partial, = (path for path in batch.parent.iterdir() if path != batch)
                report = json.loads((partial / "oneshot/run.json").read_text(encoding="utf-8"))
                self.assertTrue(report["error"])
                self.assertTrue(
                    "[REDACTED]" in report["error"] or "[скрыто]" in report["error"],
                    report["error"],
                )
                self.assertTrue(any(entry["kind"] == "window" for entry in report["entries"]))
                self.assertNotIn("reject-fixture", json.dumps(report))
                self.assertNotIn("reject-fixture", (partial / "oneshot/report.html").read_text(encoding="utf-8"))
                self.assertNotIn("reject-fixture", (partial / "oneshot/report.md").read_text(encoding="utf-8"))
                self.assertTrue((partial / "index.html").is_file())
                other = json.loads((partial / "evening/run.json").read_text(encoding="utf-8"))
                self.assertIsNone(other["error"])
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    unittest.main()
