#!/usr/bin/env python3
"""The web server of the demo app, on this computer only: its files and, until it comes from npm, the SDK.

Usage: serve.py PORT SERVER    SERVER: the address of the subimago-server, which the app reads from config.json

Any web server will do for an app that uses the SDK. The two headers below are what it has to send for machines with
several cores at once: they let the page share memory. The page must also be on localhost or https.
"""
import functools
import json
import os
import sys
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

DEMO = os.path.dirname(os.path.abspath(__file__))
SDK = os.path.join(DEMO, "..", "..", "sdk")


class Handler(SimpleHTTPRequestHandler):
    extensions_map = {**SimpleHTTPRequestHandler.extensions_map, ".js": "text/javascript", ".wasm": "application/wasm"}

    def translate_path(self, path):
        if path.split("?")[0].startswith("/sdk/"):
            self.directory = SDK
            path = path[len("/sdk"):]
        else:
            self.directory = DEMO
        return super().translate_path(path)

    def do_GET(self):
        if self.path.split("?")[0] != "/config.json":
            return super().do_GET()
        body = json.dumps({"server": self.server.subimago}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def end_headers(self):
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    httpd = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), functools.partial(Handler, directory=DEMO))
    httpd.subimago = sys.argv[2]
    print(f"the demo is at http://127.0.0.1:{httpd.server_port}/ (Ctrl-C stops it)", flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
