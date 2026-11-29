#!/usr/bin/env python3
"""Exercise the desktop account client with a disposable TLS OIDC issuer and Secret Service."""

import argparse
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.parse

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import padding, rsa

CLIENT, SUBJECT, SCOPE = "local-client", "local-subject", "devatlas/api"
DEVICE = "ab" * 16


def encode(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def jwt(key, claims):
    header = encode(b'{"alg":"RS256","kid":"local-key"}')
    data = f"{header}.{encode(json.dumps(claims).encode())}".encode()
    return f"{data.decode()}.{encode(key.sign(data, padding.PKCS1v15(), hashes.SHA256()))}"


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        uri = urllib.parse.urlsplit(self.path)
        server = self.server
        if uri.path == "/.well-known/openid-configuration":
            self.send_json({"issuer": server.origin, "authorization_endpoint": server.origin + "/auth",
                            "token_endpoint": server.origin + "/token", "jwks_uri": server.origin + "/keys",
                            "response_types_supported": ["code"], "subject_types_supported": ["public"],
                            "id_token_signing_alg_values_supported": ["RS256"]})
        elif uri.path == "/keys":
            public = server.key.public_key().public_numbers()
            def integer(number):
                return encode(number.to_bytes((number.bit_length() + 7) // 8, "big"))
            self.send_json({"keys": [{"kty": "RSA", "kid": "local-key", "use": "sig", "alg": "RS256",
                                     "n": integer(public.n), "e": integer(public.e)}]})
        elif uri.path == "/auth":
            auth = dict(urllib.parse.parse_qsl(uri.query))
            assert auth["client_id"] == CLIENT and auth["response_type"] == "code"
            assert auth["code_challenge_method"] == "S256" and set(auth["scope"].split()) == {"openid", SCOPE}
            assert auth["redirect_uri"].startswith("http://localhost:")
            server.challenge, server.nonce = auth["code_challenge"], auth["nonce"]
            self.send_json({"redirect": auth["redirect_uri"], "state": auth["state"]})
        elif uri.path == "/v1/account/export":
            assert self.headers.get("Authorization") == f"Bearer {server.access}"
            self.send_json({"subject": SUBJECT})
        else:
            self.send_error(404)

    def do_POST(self):
        assert self.path == "/token"
        values = dict(urllib.parse.parse_qsl(self.rfile.read(int(self.headers["Content-Length"])).decode()))
        server = self.server
        assert values["client_id"] == CLIENT
        if values["grant_type"] == "authorization_code":
            assert values["code"] == "one-time-code"
            assert encode(hashlib.sha256(values["code_verifier"].encode()).digest()) == server.challenge
        else:
            assert values["grant_type"] == "refresh_token" and values["refresh_token"] == "fixture-refresh"
        now = int(time.time())
        claims = {"iss": server.origin, "sub": SUBJECT, "iat": now, "exp": now + 120}
        access = claims | {"client_id": CLIENT, "scope": SCOPE, "token_use": "access"}
        if server.fault == "scope":
            access["scope"] = "wrong/scope"
        if server.fault == "expired":
            access["exp"] = now - 1
        server.access = jwt(server.key, access)
        if server.fault == "signature":
            server.access = server.access.rsplit(".", 1)[0] + "." + encode(bytes(256))
        identity = claims | {"aud": CLIENT, "nonce": server.nonce}
        if server.fault == "nonce":
            identity["nonce"] = "wrong"
        if server.fault == "audience":
            identity["aud"] = "different-client"
        self.send_json({"access_token": server.access, "refresh_token": "fixture-refresh", "token_type": "Bearer",
                        "id_token": jwt(server.key, identity), "expires_in": 120})

    def do_DELETE(self):
        assert self.headers.get("Authorization") == f"Bearer {self.server.access}"
        if self.path == "/v1/account":
            self.send_json({"deleted": True})
        elif self.path == "/v1/devices/" + DEVICE:
            self.send_json({"revoked": DEVICE})
        else:
            self.send_error(404)


BROWSER = """#!/usr/bin/python3
import json, os, ssl, sys, urllib.error, urllib.parse, urllib.request
tls = ssl.create_default_context(cafile=os.environ['DEVATLAS_TEST_ACCOUNT_CA'])
with urllib.request.urlopen(sys.argv[1], context=tls, timeout=6) as response:
    guide = json.load(response)
for suffix in ('state=wrong&code=one-time-code',
               urllib.parse.urlencode({'state': guide['state'], 'code': 'one-time-code'}) + '&state=duplicate'):
    try:
        urllib.request.urlopen(guide['redirect'] + '?' + suffix, timeout=5)
        raise AssertionError('callback accepted invalid state')
    except urllib.error.HTTPError as error:
        assert error.code == 400
params = urllib.parse.urlencode({'state': guide['state'], 'code': 'one-time-code'})
with urllib.request.urlopen(guide['redirect'] + '?' + params, timeout=5) as callback:
    assert callback.status == 200
"""


def run_fixture(work, binary, secret_tool):
    cert, tls_key = work / "cert.pem", work / "key.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
                    "-addext", "basicConstraints=critical,CA:FALSE", "-out", cert, "-keyout", tls_key],
                   check=True, capture_output=True)
    tools = work / "tools"
    tools.mkdir()
    (tools / "secret-tool").symlink_to(secret_tool)
    browser = tools / "xdg-open"
    browser.write_text(BROWSER)
    browser.chmod(0o700)
    for folder in ("runtime", "data", "cache", "config", "state"):
        (work / folder).mkdir(mode=0o700)
    env = os.environ | {"XDG_RUNTIME_DIR": str(work / "runtime"), "XDG_DATA_HOME": str(work / "data"),
                        "XDG_CACHE_HOME": str(work / "cache"), "XDG_CONFIG_HOME": str(work / "config"),
                        "XDG_STATE_HOME": str(work / "state"), "DEVATLAS_TEST_ACCOUNT_CA": str(cert),
                        "DEVATLAS_TEST_TOOL_DIR": str(tools), "NO_PROXY": "127.0.0.1,localhost"}
    env.pop("GNOME_KEYRING_CONTROL", None)
    env.pop("SSH_AUTH_SOCK", None)
    subprocess.run(["gnome-keyring-daemon", "--unlock", "--components=secrets"], env=env,
                   input=b"fixture-keyring-password", capture_output=True, check=True, timeout=10)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, tls_key)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        server.origin = f"https://127.0.0.1:{server.server_port}"
        server.fault = None
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]

        def command(*arguments, status=0):
            result = subprocess.run([binary, "account", *arguments], env=env, capture_output=True, text=True, timeout=25)
            assert result.returncode == status, result.stderr
            assert "fixture-refresh" not in result.stdout and "fixture-refresh" not in result.stderr
            return json.loads(result.stdout) if status == 0 else result.stderr

        try:
            assert command("status") == {"configured": False, "signed_in": False}
            command("configure", server.origin, CLIENT, str(port), server.origin, SCOPE)
            for fault in ("nonce", "audience", "scope", "expired", "signature"):
                server.fault = fault
                assert "verification failed" in command("sign-in", status=1)
                assert command("status")["signed_in"] is False
            server.fault = None
            assert command("sign-in")["subject"] == SUBJECT
            assert command("status")["signed_in"] is True
            assert command("export") == {"subject": SUBJECT}
            assert command("revoke-device", DEVICE)["revoked"] == DEVICE
            assert command("sign-out")["signed_in"] is False
            assert command("status")["signed_in"] is False
            assert "sign in" in command("export", status=1)
            command("sign-in")
            assert command("delete", "--yes")["deleted"]
            assert command("status")["signed_in"] is False
        finally:
            server.shutdown()
            worker.join(timeout=5)
    print("PASS TLS OpenID code+PKCE, state and JWT checks, Secret Service, export, device revoke, sign-out and delete")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--secret-tool", type=Path, default=Path("/usr/bin/secret-tool"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="devatlas-oidc-") as folder:
        run_fixture(Path(folder), args.bin_dir.resolve() / "devatlas", args.secret_tool.resolve())
