"""Run behind a trusted TLS proxy on port 443 for two DNS names.

Forward headers intact. Export LM_SECRET_TEST_HOST and LM_SECRET_TEST_OTHER_HOST
with those names, then run this test separately from the standard VM suite.

    cargo test --locked -p lm --test cli https_fixture_exec_secret_headers_and_rotation -- --ignored
"""
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Fixture(BaseHTTPRequestHandler):
    def do_GET(self):
        auth = self.headers.get("Authorization")
        basic = base64.b64encode(b"fixture-user:fixture-pass").decode()
        checks = {
            "/probe": True,
            "/basic": auth == "Basic " + basic,
            "/custom": self.headers.get("X-Key") == "fixture-key"
            and self.headers.get("X-Unrelated") == "$LM_TEST_KEY$",
            "/one": auth == "Bearer fixture-token-one",
            "/two": auth == "Bearer fixture-token-two",
        }
        self.send_response(204 if checks.get(self.path) else 400)
        self.end_headers()


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", 8765), Fixture).serve_forever()
