"""Synthetic pages for the disposable desktop fixture."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socket import socket
from threading import Thread

PAGE = b"""<!doctype html>
<meta charset="utf-8">
<title>SPACE desktop fixture</title>
<style>
 body { margin: 14px; background: #fafafa; }
 #target { background: #1695d3; width: 144px; height: 72px; color: white; }
 #animation { position: fixed; right: 12px; top: 12px; width: 30px; height: 30px;
              background: #dfa323; animation: flash 500ms infinite alternate; }
 @keyframes flash { to { background: #353535; } }
 #drag { display: block; margin-top: 12px; border: 2px solid #333; }
</style>
<button id="target" onclick="document.querySelector('#count').textContent =
  Number(document.querySelector('#count').textContent) + 1">Desktop target</button>
<span id="count">0</span>
<input id="text" aria-label="Fixture text">
<a id="download" href="/fixture.txt">Fixture file</a>
<div id="animation" aria-hidden="true"></div>
<canvas id="drag" width="410" height="210"></canvas>
<script>
const path = location.pathname;
document.title += ' ' + path;
if (path === '/desktop-proxy') {
  fetch('http://127.0.0.1:18998/preflight', {
    method: 'PUT', headers: { 'X-Fixture': 'preflight' }
  }).then(() => '/cors-allowed', () => '/cors-denied').then(status => fetch(status));
}
const drag = document.querySelector('#drag');
const ctx = drag.getContext('2d');
ctx.fillStyle = '#9f2dcb';
ctx.fillRect(0, 0, 410, 210);
drag.onpointerdown = event => drag.setPointerCapture(event.pointerId);
drag.onpointermove = event => {
  if (event.buttons === 1) {
    ctx.fillStyle = '#2af183';
    ctx.fillRect(0, 0, event.offsetX, 210);
  }
};
</script>
"""
DOWNLOAD = b"space desktop fixture download\n"


class Pages(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        if self.path == "/fixture.txt":
            self.send_bytes("text/plain", DOWNLOAD, "fixture.txt")
        elif self.path == "/redirect-to-canary":
            Path("redirect-requested").touch()
            self.send_response(302)
            self.send_header("Location", "http://127.0.0.1:18998/")
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif self.path in ("/cors-allowed", "/cors-denied"):
            Path(self.path[1:]).touch()
            self.send_bytes("text/plain", b"OK")
        else:
            if self.path == "/desktop-proxy":
                Path("desktop-proxy-requested").touch()
            self.send_bytes("text/html; charset=utf-8", PAGE)

    def send_bytes(self, mime: str, data: bytes, filename: str | None = None) -> None:
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        if filename:
            self.send_header("Content-Disposition", f'attachment; filename="{filename}"')
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, _format: str, *args: object) -> None:
        pass


class Canary(Pages):
    def do_GET(self) -> None:
        self.send_bytes("text/plain", b"local canary fixture\n")


class CanaryServer(ThreadingHTTPServer):
    def get_request(self) -> tuple[socket, tuple[str, int]]:
        connection = super().get_request()
        Path("canary-contacted").touch()
        return connection


canary = CanaryServer(("127.0.0.1", 18998), Canary)
Thread(target=canary.serve_forever, daemon=True).start()
tunnel = ThreadingHTTPServer(("127.0.0.1", 18997), Pages)
Thread(target=tunnel.serve_forever, daemon=True).start()
ThreadingHTTPServer(("127.0.0.1", 18999), Pages).serve_forever()
