"""The Argo CD upstream the e2e Argo CD pass (plugin-verify.sh) binds the
plugin's `argocd` connection to. Python standard library only: it runs in a
stock python image, from a ConfigMap.

The pass checks the plugin runtime and the broker, not Argo CD logic: the
plugin's standby check reads `GET /api/version` through the broker's read
proxy, and the pass asks this server whether that read arrived, and whether
every request carried the credential the connection is bound to. The plugin's
own repository tests its Argo CD logic against a full fake.

  python3 -I fake-argocd.py --port 18080     (env FAKE_ARGOCD_TOKEN)

Argo routes need `Authorization: Bearer $FAKE_ARGOCD_TOKEN` and answer 401
without it. Every Argo request is recorded. Control routes, open:
  GET /_fake/healthz    "ok"
  GET /_fake/requests   [{"path_and_query": "...", "authorized": true}, ...]
"""

import argparse
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN = os.environ.get("FAKE_ARGOCD_TOKEN") or None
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

    def argo(self):
        auth = self.headers.get("authorization") or ""
        authorized = TOKEN is None or auth == f"Bearer {TOKEN}"
        with LOCK:
            SEEN.append({"path_and_query": self.path, "authorized": authorized})
        if not authorized:
            return self.reply(401, {"error": "invalid session", "code": 16, "message": "invalid session"})
        if self.path.split("?", 1)[0] == "/api/version":
            return self.reply(200, {"Version": "v2.13.0+fake"})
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
