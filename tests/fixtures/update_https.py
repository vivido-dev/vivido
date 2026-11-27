"""Serve one interrupted and one complete copy of an inert updater test payload."""

import http.server
from pathlib import Path
import select
import ssl
import subprocess
import sys

PAYLOAD = b"v" * (128 * 1024)


class Asset(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/fixture.pkg":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(PAYLOAD)))
        self.end_headers()
        self.server.requests += 1
        count = len(PAYLOAD) // 2 if self.server.requests == 1 else len(PAYLOAD)
        self.wfile.write(PAYLOAD[:count])
        if self.server.requests == 1:
            self.wfile.flush()
            if not select.select([sys.stdin], [], [], 10)[0] or sys.stdin.readline() != "cut\n":
                raise RuntimeError("test did not observe the partially staged file")

    def log_message(self, *_args):
        pass


def main(directory):
    certificate = directory / "cert.pem"
    key = directory / "key.pem"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
         "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
         "-addext", "basicConstraints=critical,CA:FALSE",
         "-keyout", str(key), "-out", str(certificate)],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=10,
    )
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(certificate, key)
    with http.server.HTTPServer(("127.0.0.1", 0), Asset) as server:
        server.requests = 0
        server.timeout = 20
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        print(server.server_port, flush=True)
        for _ in range(2):
            server.handle_request()
        if server.requests != 2:
            raise RuntimeError("updater did not fetch both asset bodies")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
