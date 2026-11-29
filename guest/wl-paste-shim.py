#!/usr/bin/env python3
import json
import os
import socket
import sys

sock_path = os.environ.get("WLPROXY_SOCKET", "/run/wlproxy/wlproxy.sock")

SILENCE_LIMIT = 10

try:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(SILENCE_LIMIT)
    s.connect(sock_path)
    s.sendall((json.dumps({"argv": sys.argv[1:]}) + "\n").encode())
    s.shutdown(socket.SHUT_WR)

    buf = s.makefile("rb")
    hdr = json.loads(buf.readline().decode("utf-8"))
    remaining = int(hdr["len"])
    while remaining > 0:
        chunk = buf.read(min(remaining, 1 << 20))
        if not chunk:
            break
        sys.stdout.buffer.write(chunk)
        remaining -= len(chunk)
except (OSError, ValueError, KeyError, TypeError):
    sys.exit(1)
sys.stdout.buffer.flush()
sys.exit(int(hdr.get("exit", 1)))
