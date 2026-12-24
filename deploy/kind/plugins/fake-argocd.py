"""The Argo CD upstream the e2e Argo CD pass (plugin-verify.sh) binds the
plugin's `argocd` connection to. Python standard library only: it runs in a
stock python image, from a ConfigMap.

The pass checks the plugin runtime, the broker and a gate from its opening to
its answer. The plugin's own repository tests its reading of Argo CD's answers
in detail.

  python3 -I fake-argocd.py --port 18080
      (env FAKE_ARGOCD_TOKEN and FAKE_ARGOCD_SECOND_TOKEN)

Argo routes need `Authorization: Bearer` with one of the two tokens and answer
401 without it. Every Argo request is recorded. An application is what
gate-check.py last put there, and only the token it names may read it: the
other gets a 403, as from Argo CD. Control routes, open:
  GET /_fake/healthz      "ok"
  GET /_fake/requests     [{"path_and_query": "...", "authorized": true}, ...]
  PUT /_fake/apps/<name>  {"reader": "first" or "second", "application": {...},
                           "managed": {...}}
"""

import argparse
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKENS = {
    os.environ["FAKE_ARGOCD_TOKEN"]: "first",
    os.environ["FAKE_ARGOCD_SECOND_TOKEN"]: "second",
}
APPS = {}
SEEN = []
LOCK = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    def reply(self, status, body):
        data = body.encode() if isinstance(body, str) else json.dumps(body).encode()
        self.send_response(status)
        ctype = "text/plain" if isinstance(body, str) else "application/json"
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/_fake/healthz":
            return self.reply(200, "ok")
        if self.path == "/_fake/requests":
            with LOCK:
                return self.reply(200, list(SEEN))
        self.argo()

    def do_POST(self):
        self.argo()

    def do_PUT(self):
        if not self.path.startswith("/_fake/apps/"):
            return self.reply(404, "not found")
        app = json.loads(self.rfile.read(int(self.headers["content-length"])))
        with LOCK:
            APPS[self.path.removeprefix("/_fake/apps/")] = app
        self.reply(200, "ok")

    def argo(self):
        auth = self.headers.get("authorization") or ""
        reader = TOKENS.get(auth.removeprefix("Bearer "))
        authorized = reader is not None
        with LOCK:
            SEEN.append({"path_and_query": self.path, "authorized": authorized})
        if not authorized:
            return self.reply(401, {"error": "invalid session", "code": 16, "message": "invalid session"})
        if self.path.split("?", 1)[0] == "/api/version":
            return self.reply(200, {"Version": "v2.13.0+fake"})
        name, _, part = self.path.split("?", 1)[0].removeprefix("/api/v1/applications/").partition("/")
        with LOCK:
            app = APPS.get(name)
        if app is not None and part in ("", "managed-resources"):
            if app["reader"] != reader:
                return self.reply(403, {"error": "permission denied", "code": 7, "message": "permission denied"})
            return self.reply(200, app["managed"] if part else app["application"])
        return self.reply(404, {"error": "not found", "code": 5, "message": "not found"})

    def log_message(self, fmt, *args):
        print(fmt % args, flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=18080)
    port = parser.parse_args().port
    ThreadingHTTPServer(("0.0.0.0", port), Handler).serve_forever()


if __name__ == "__main__":
    main()
