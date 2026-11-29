#!/usr/bin/env python3
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

SHIM = Path(__file__).resolve().parent.parent / "guest" / "wl-paste-shim.py"


def request_line(*argv):
    return (json.dumps({"argv": list(argv)}) + "\n").encode()


def reply(exit_status, output):
    return json.dumps({"exit": exit_status, "len": len(output)}).encode() + b"\n" + output


class WlPasteShimTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.path = os.path.join(scratch.name, "wlproxy.sock")
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(self.path)
        self.listener.listen(1)
        self.addCleanup(self.listener.close)
        self.requests = []

    def serve(self, answer):
        def run():
            connection, _ = self.listener.accept()
            self.addCleanup(connection.close)
            self.requests.append(connection.makefile("rb").readline())
            connection.sendall(answer)
        service = threading.Thread(target=run)
        service.start()
        self.addCleanup(service.join)

    def call(self, *argv):
        return subprocess.run(
            [sys.executable, str(SHIM), *argv],
            env={**os.environ, "WLPROXY_SOCKET": self.path},
            capture_output=True,
        )

    def test_the_output_and_the_exit_status_come_back(self):
        image = b"\x89PNG\r\n\x1a\n\x00line\n"
        self.serve(reply(3, image))
        run = self.call("--type", "image/png")
        self.assertEqual(self.requests, [request_line("--type", "image/png")])
        self.assertEqual(run.stdout, image)
        self.assertEqual(run.returncode, 3)

    def test_a_service_that_never_answers_reads_as_an_empty_clipboard(self):
        self.serve(b"")
        run = self.call("-l")
        self.assertEqual(run.stdout, b"")
        self.assertNotEqual(run.returncode, 0)

    def test_without_a_service_the_clipboard_is_empty(self):
        self.listener.close()
        os.unlink(self.path)
        self.assertNotEqual(self.call("-l").returncode, 0)


if __name__ == "__main__":
    unittest.main()
