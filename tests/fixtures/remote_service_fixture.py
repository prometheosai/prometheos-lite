#!/usr/bin/env python3
"""Deterministic HTTPS fixture for the governed remote-service harness
(issue #154, Slice I).

A REAL TLS endpoint on loopback: the test suite spawns one fixture process
per test case and any HTTPS request it makes crosses an actual TLS handshake
with a certificate chain anchored in the embedded test CA. It is NOT a real
remote provider and proves transport behavior only.

Behavior is selected by environment variables:
  REMOTE_SERVICE_FIXTURE_MODE     ok | ok-no-usage | ok-json | model-mismatch |
                                  missing-model | malformed | oversize |
                                  redirect | status-500 | slow | secret-echo
                                  | require-auth
  REMOTE_SERVICE_FIXTURE_CERT     server (default) | wronghost
  REMOTE_SERVICE_FIXTURE_COUNT_FILE  when set, each request appends a line
  REMOTE_SERVICE_FIXTURE_API_KEY  secret for secret-echo / require-auth
  REMOTE_SERVICE_FIXTURE_EXPECT_AUTH  expected "Bearer <key>" for require-auth
  REMOTE_SERVICE_FIXTURE_REQUEST_LOG  when set, each POST body is appended as
                                      one line of JSON for wire assertions

Prints `PORT=<port>` on stdout once listening; runs until killed by the
parent test process.
"""

import json
import os
import ssl
import sys
import tempfile
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

CA_PEM = """-----BEGIN CERTIFICATE-----
MIIDGjCCAgKgAwIBAgIUSuMsAXcbc4C0wB2OkeNJVwudidEwDQYJKoZIhvcNAQEL
BQAwJTEjMCEGA1UEAwwaUHJvbWV0aGVPUyBTbGljZS1JIFRlc3QgQ0EwHhcNMjYx
MTI5MTcyOTA4WhcNMzYxMTI2MTcyOTA4WjAlMSMwIQYDVQQDDBpQcm9tZXRoZU9T
IFNsaWNlLUkgVGVzdCBDQTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEB
AOtIBYsIeNdUYxlClHMn5QVs6UUjIRLXu62pX6iVYzHf/iV+QQauDVgvz3PxM1fc
+ybGBGYob9Past1AkZCUaUCLPhkgi8pZPJf65v+coLI41Nm/zkn5hSFKJBLBpN8Z
bvoEBypyG9Ik8sL95VMu/xfXg8bY12wTRg6arKwckaP1yxVeEmErVFH6n2zkrqHS
1Wh5927NKvTMljK+jD+a0q7RLuGLUsNgKPcgavHTB9B3e50W3Q+5PlHnxFrLTgMa
7BdkzEaYsmkXLJgKtkahm11Euzg2QUWQfkMaB6HU3V3oxiEkm97qwBrIKbOxhfCo
Kv9GAKaVZBfvxOQCYgF76mcCAwEAAaNCMEAwHQYDVR0OBBYEFPjP/kBJaSzxE3nu
8XQIKICMbWe2MA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMA0GCSqG
SIb3DQEBCwUAA4IBAQBrCOcD2Yj5+DcU4hBH8Z/CMqdmxGv0JRAjDp6shW3Av2/w
XekP85iWZb6dNkwkD6b4V5jZWwABDb/f2JBTZ4PZ1mo+u3c9xxFBjd0/xVqgu0dJ
T75getcdHhdMn8sBPtNhFT/3DTRMEJ5fRJAjIJCh/h8JwRy+NUE+Mn8mR6tuw+qn
K/HT1CB+vmMiPE0P0EW+Y7AqbggEa+JIU8vmd09sthdii/pcyjQV/piR5+SN/hiu
d82RlDRl+VNaVR1xhXd0zZtK9rJEzN3dTQZaIiiB3k2n/UakZr9zoMIpLdZhWHD6
ihNela8LObrFWSZOpIBl4UNE0tP7QQ0sAZZKZXvk
-----END CERTIFICATE-----
"""

SERVER_CERT = """-----BEGIN CERTIFICATE-----
MIIDGDCCAgCgAwIBAgIUNuZAXO7ZcIx9WWRb/tMfiA1BD+8wDQYJKoZIhvcNAQEL
BQAwJTEjMCEGA1UEAwwaUHJvbWV0aGVPUyBTbGljZS1JIFRlc3QgQ0EwHhcNMjYx
MTI5MTcyOTA4WhcNMjcwNjE3MTcyOTA4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3Qw
ggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCl+t+UsrAwLjNkkQQC4h1e
OZJdKyX9NDx0Nhcs07vDgz0fpJfuPLhlHBy7gAdf9pK33AmJ1pLnfXqLn0r+BLoc
XtaciYMw7xvKLrfQVTWuwXaN2E5eSQmZi3Y/zZdS6YkY2kasHqJ9IpdpdHcLv8cR
qmSnm/byUOGg6eMMe9RabiuKr4zX/B6TcUEhd2zDaQU39Exbd8OecFssD9Ar3YGz
yOMPHrB1aHo31KRLzmHSe7U0A3pU8c+bU5lE+npaaZ9hLEa/gaAWvjQEEEKRWB2q
We7lUiw+SJfQh1U+0n910LG70ZDwJBRrwgGpD2iPcJ0GT65VAH2p+yVMMrjIM3HT
AgMBAAGjUTBPMBoGA1UdEQQTMBGCCWxvY2FsaG9zdIcEfwAAATAMBgNVHRMBAf8E
AjAAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMA4GA1UdDwEB/wQEAwIFoDANBgkqhkiG
9w0BAQsFAAOCAQEARNgWNrAA+M0WbViCmwfDH0Q/1fRcDUr4OPl6K8jd7iNoWZzR
GJF+hSIsE4EvJrA9enl4e4Uf79IXJzhVotMMjtgLKDpv72mZnl+tSVd57s2Fllkh
7htY+WiTwBsvMGECemE2YhL0AS25RD8l1mX9qC/5b9okPAWr3FjgJqOTwYGqA8BW
d+SkZ5IjOf9McBpwxwL01qAVNmhbQIe1BU7ZkChEz2FhbrvGH89j5Q20FqLiap2A
vYoLvUSyFU59JLc48V2pIQrh08b5FJcrdSVhEk3F6cnIBJZEqJyAVjJp1VxoNmob
EQjmxr6gbZcMYEgD9k7HNfJ0fFQwpc2bz5LzOQ==
-----END CERTIFICATE-----
"""

SERVER_KEY = """-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCl+t+UsrAwLjNk
kQQC4h1eOZJdKyX9NDx0Nhcs07vDgz0fpJfuPLhlHBy7gAdf9pK33AmJ1pLnfXqL
n0r+BLocXtaciYMw7xvKLrfQVTWuwXaN2E5eSQmZi3Y/zZdS6YkY2kasHqJ9Ipdp
dHcLv8cRqmSnm/byUOGg6eMMe9RabiuKr4zX/B6TcUEhd2zDaQU39Exbd8OecFss
D9Ar3YGzyOMPHrB1aHo31KRLzmHSe7U0A3pU8c+bU5lE+npaaZ9hLEa/gaAWvjQE
EEKRWB2qWe7lUiw+SJfQh1U+0n910LG70ZDwJBRrwgGpD2iPcJ0GT65VAH2p+yVM
MrjIM3HTAgMBAAECggEAE20p9vb1DSaTKE2ayRWa91jIqzPuJdUT0Ew2aS489zSo
lkgG6kDcGiVwrXdeJZqv8GoGCcZ9+i8jBS13MwTtnX1yI+8qVjNeLstKA0290z7c
d9ydy4ZD499BT1VqRS+FNs3xYJrTTM8cJqEVf+AJ1iT50+46uIDD77gANYlWwOCc
q98wlopsbF6C/fmvELOsu/NS6cbAxHu2vZxqZhCbyEhUOIUI/6/iF5rF9DzyK/Go
/0n6edEz4up9V1WdfSb2o2moscJH0KK23b9JOe2zxfZZQCnrwG721DLOdtuVnrLe
ty2J5UN3kLiX4N/la6Ym6DuN8i3ihnRxW0cJuJNDZQKBgQDia4hdOLq/aD7cb1AW
ZaSlLLYtv5zvxibQqustqZImczGHiQpjaQMOxF553LLdOBKm6g1qeJTXHQcVpkH9
g75VSH8NCkM5uBZH+u0KmIAtP6WIni9vn3s1oBcELNqGvlV7lq3aFddZsG9iTbyT
Z3ZLUaNQGjZWnWMhyE+r0tJ7nwKBgQC7qfZ13jMSaf5M2aWKyPEQ4AmK2yTq7qYd
YBSQiZHdjOpPXR6/IdOdB4hWFm85ewbz/c0V9V8ZkEq8mKokeGdyIiUnTfvIHDB9
qshOnAw6/KXXUTnNLdJuWU0q823ig13+sQmUWZhYZ2Fao7Q1vaTUBVMI8x+Ra2D3
9dCPplTdTQKBgA105KLdt0Oe93V0bCcYnWNvt9gaNkKN3Uqzjcyl8li0qfHrNCHa
YOMkypSliD/bkEg5StjUF8x9HimsOunNRaed6mck///TMAfRIvtpOtz1lmn7NMiG
ivUR8aw+2jH95+izeNuoRqc+9C+8fQOpt38cd/9Pv4EAU57zX8DPg9DzAoGAUy2q
R+QMzwSb6oQtk64s60Xh9OHdIyRUDIEhnE7dkE19LWAg2KatnNRR4ZZgBiI5mrvL
wwfW9wW1mpIwF6omb7gir6EpEDEubQTdc7pG0X5aI22lKQQ+WRrL0VXERrnjV5gw
nsh3dfecdwhIP+mmvTL+8uCQBWyKtl0F7CXVR6ECgYEAqqMfi/agal5wXNMdc0fW
qOAVbuk9TbP/SIh4ig9lsastBsjtqlWMtpmWNgol54gY4qCJnKT13QlXZizZ7SOc
BmbANXgIljgIb7PNTCtpGysq1AihTAXuLrnPsUvzpOYlzXbY9L3/wimQR8KkLYHJ
voGNggAOoFty+b/icJLfnEc=
-----END PRIVATE KEY-----
"""

WRONGHOST_CERT = """-----BEGIN CERTIFICATE-----
MIIDMjCCAhqgAwIBAgIUNuZAXO7ZcIx9WWRb/tMfiA1BD/AwDQYJKoZIhvcNAQEL
BQAwJTEjMCEGA1UEAwwaUHJvbWV0aGVPUyBTbGljZS1JIFRlc3QgQ0EwHhcNMjYx
MTI5MTcyOTA4WhcNMjcwNjE3MTcyOTA4WjAkMSIwIAYDVQQDDBl3cm9uZ2hvc3Qt
Zml4dHVyZS5pbnZhbGlkMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA
x1SLCVBfMUaL2OItVtGl+SUhRRSn98n5eU9WExFYLYmW7JrhAKjUvYkStgKRgwZa
zCkeQr60G3PcVph8AX2Kfbi/pMYCkSveIv0obr+k2+uiF4bR6DuFK+nmP6Z6R6F1
HqjgQ4+bQCzFkl1jT5zLyZxtOHp0/tFFumzKPNmAbVvXKxnBJGHnBMwdXYuO7KCp
aHIPzqZ0/7ZxVr0waxnE32+fHblQC6buLK990i3TfHZXkHeBnCUZAYiW7pwVsGCy
OuSf2iL3CsfuZ+P8W+MfZe4hNGQfczCfffVQjXIX0uw/78FYTEBHSZKk2HHpkXAC
oltv7+w85Ul/Jv+8xw0QoQIDAQABo1swWTAkBgNVHREEHTAbghl3cm9uZ2hvc3Qt
Zml4dHVyZS5pbnZhbGlkMAwGA1UdEwEB/wQCMAAwEwYDVR0lBAwwCgYIKwYBBQUH
AwEwDgYDVR0PAQH/BAQDAgWgMA0GCSqGSIb3DQEBCwUAA4IBAQBDWaGIJKsbN2Cu
73l1QCSDdzSmfsysUaD/5Bsg7jfgG9/bf7sNMmkQUBAhftYuijLf15NJv51YyeCx
UjZ/Rc/gbNNtFNjqgaUScvAAmwb1RqrraT0FjEX5esL8vT2FdN5SYudHq+jxTxNx
1tUKNCq1bYtFr/iz3bTvm/jYCbI0zA2E0tmDvxltDbUv8M0PmaBnWcDasQ0GzZzJ
1FyRcrDXpdKO50XVsP5auU9AWOEJYvKo+k6LCRA3LC3M7I3Jen4GYfTYF7A1pRDr
OJXWrE8gDwJiVDEuliCkI1Ty6tb1iDGL/oMGeF+eIdv49TpjTH232I3BgZ8zReJd
qMXKpcc3
-----END CERTIFICATE-----
"""

WRONGHOST_KEY = """-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDHVIsJUF8xRovY
4i1W0aX5JSFFFKf3yfl5T1YTEVgtiZbsmuEAqNS9iRK2ApGDBlrMKR5CvrQbc9xW
mHwBfYp9uL+kxgKRK94i/Shuv6Tb66IXhtHoO4Ur6eY/pnpHoXUeqOBDj5tALMWS
XWNPnMvJnG04enT+0UW6bMo82YBtW9crGcEkYecEzB1di47soKlocg/OpnT/tnFW
vTBrGcTfb58duVALpu4sr33SLdN8dleQd4GcJRkBiJbunBWwYLI65J/aIvcKx+5n
4/xb4x9l7iE0ZB9zMJ999VCNchfS7D/vwVhMQEdJkqTYcemRcAKiW2/v7DzlSX8m
/7zHDRChAgMBAAECggEACBucfy+9e4Hg2NzUVsp2y5RSzt5I+ceFpgVP3T0wnsOQ
t8WR/uafJql/cRdYJ2H4CgNnJ3Rd25sCHKSdsKrUWgpMg02Jl7GW2sn83cpeUJK8
WGQjwCRBpbhhJPgm06iR3MImQyFBgaIAlFRHoJqiYGxENg6nGSFWin9313NKachG
7cSkRHsRzSV7wxL0GgrEwlR448eQ9DbnARGAzsquZQd7KD4ezLHTBwAjiqj7efVO
3h/eNjTANtlnVrMHkFJi/qi/FjFx6YmIr+tDQBCsdTCk3k1Fdz4W3KpA8KPMfTYi
ZqbFujUcsKI8ZM/N0PEHCp/bQaEL6lLShTyvGD6rlQKBgQDnJjjn48YjNucd48nu
T+W243DYVre2CgKzsOfHcxZ7byLzJwcduc0i8cogKmexUG3fcsIfeykKJ+wTcm7k
r95nJ5hH3LcXdDzVVBE7f3sJqnYy77NoLV0h+yI/IaCAa4e7poZnC6SdEP96DkNo
4GyR27lwihBtndYZH6+fUbLi1QKBgQDcwpWzCyI7ZITai58uw/jiO4Rst/eCsjRn
b9zEuVoz7lrRlkzgr3iWTwXedHdNIOPTSCgP/U/avhYrXWkdYKSL8Peedb9peBsm
Ye1KTP0T8dyFC5v4mQ61Zt4mV7Nst1ousXUaHcmaQYNX0x4kC0aFbrNLh4mBUBIn
9ibD16oknQKBgQCKFCYYN9NLg+eJzmH5DxdNKg5l3V9+yfoVN08tsM00TQ5Wq/Cv
TCeDgWZZ0psAq+gGe/oEbkD0xSZb85bU204C1v87plhlFVWlpcNphFyOSJq1EMVe
LQMeYnNxvPew3wtFCFPvSGA8R0QluFGCW9XfR5893+uyX3/eoDP7+wTeRQKBgQCo
G31HtGjC9Y69paj4Qb+a91umNolCe1Wwltx06fiopw99noi4aKbZPx/nAKWAlFUp
JT9svac7mZjkOOO8vUVQU5Uck+nI9O8n0VaTSAFIWNtmbSq+qj8rIER2yj4VwaHp
ALV9x8UntE/CZ0ACjpuLLHtYPsQVNtY8nBN0+xvTeQKBgEIDsMtBkoWkyTURZBgb
nfBev+f11cnlVRC0LLku40EfuT7X8/IZield0LBoyRkgh1efYSk6uPQShnvPLQpU
OGod2NQK88vzwAYLLdf+ppJ7it3Ytsp0VOyBDxaqkEtjICyb3dLGe3oZx6E+j7K6
TdcMXA7O85u10t6GNSUWUs7t
-----END PRIVATE KEY-----
"""

MODE = os.environ.get("REMOTE_SERVICE_FIXTURE_MODE", "ok")
CERT_KIND = os.environ.get("REMOTE_SERVICE_FIXTURE_CERT", "server")
COUNT_FILE = os.environ.get("REMOTE_SERVICE_FIXTURE_COUNT_FILE", "")
EXPECT_AUTH = os.environ.get("REMOTE_SERVICE_FIXTURE_EXPECT_AUTH", "")
ECHO_KEY = os.environ.get("REMOTE_SERVICE_FIXTURE_API_KEY", "")
REQUEST_LOG = os.environ.get("REMOTE_SERVICE_FIXTURE_REQUEST_LOG", "")
MODEL = "tiny-remote-model"


def record_hit() -> None:
    if COUNT_FILE:
        try:
            with open(COUNT_FILE, "a", encoding="utf-8") as handle:
                handle.write("hit\n")
        except OSError:
            pass


def record_request(body: bytes) -> None:
    if REQUEST_LOG:
        try:
            with open(REQUEST_LOG, "a", encoding="utf-8") as handle:
                handle.write(body.decode("utf-8", "replace") + "\n")
        except OSError:
            pass


def usage_block():
    if MODE == "ok-no-usage":
        return None
    return {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}


def chat_response():
    if MODE == "model-mismatch":
        model = "other-model-3"
    elif MODE == "missing-model":
        model = None
    else:
        model = MODEL
    if MODE == "ok-json":
        content = json.dumps({"answer": 42})
    elif MODE == "secret-echo":
        content = ECHO_KEY + " fixture response"
    else:
        content = "fixture response"
    payload = {
        "id": "chatcmpl-fixture",
        "object": "chat.completion",
        "created": 1768000000,
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": content,
                },
                "finish_reason": "stop",
            }
        ],
    }
    usage = usage_block()
    if usage is not None:
        payload["usage"] = usage
    if MODE == "missing-model":
        payload.pop("model", None)
    if MODE == "oversize":
        payload["choices"][0]["message"]["content"] = "X" * 300000
    return json.dumps(payload).encode("utf-8")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep the test log clean
        pass

    def _send(self, code: int, body: bytes, content_type: str = "application/json") -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:
        record_hit()
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        body = self.rfile.read(length) if length > 0 else b""
        record_request(body)
        if MODE == "slow":
            time.sleep(10)
        if self.path == "/v1/chat/completions":
            if MODE == "redirect":
                self.send_response(301)
                self.send_header("Location", "https://127.0.0.1:1/health")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if MODE == "require-auth":
                if self.headers.get("Authorization", "") != EXPECT_AUTH:
                    body = json.dumps({"error": {"message": "unauthorized"}}).encode()
                    self._send(401, body)
                    return
            if MODE == "status-500":
                body = json.dumps({"error": {"message": "provider exploded with fake-secret-key-12345"}}).encode()
                self._send(500, body)
                return
            if MODE == "malformed":
                self._send(200, b"not json{{{")
                return
            self._send(200, chat_response())
            return
        self._send(404, json.dumps({"error": "not found"}).encode())

    def do_GET(self) -> None:
        record_hit()
        if self.path == "/health":
            self._send(200, json.dumps({"status": "ok"}).encode())
            return
        if MODE == "redirect" and self.path in ("/v1/redirect", "/v1/chat/completions"):
            self.send_response(301)
            self.send_header("Location", "https://127.0.0.1:1/health")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self._send(404, json.dumps({"error": "not found"}).encode())


def main() -> None:
    cert_pem, key_pem = (SERVER_CERT, SERVER_KEY) if CERT_KIND == "server" else (WRONGHOST_CERT, WRONGHOST_KEY)
    with tempfile.TemporaryDirectory() as tmp:
        cert_path = os.path.join(tmp, "fixture.crt")
        key_path = os.path.join(tmp, "fixture.key")
        with open(cert_path, "w", encoding="utf-8") as handle:
            handle.write(cert_pem)
        with open(key_path, "w", encoding="utf-8") as handle:
            handle.write(key_pem)
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(cert_path, key_path)
        server = HTTPServer(("127.0.0.1", 0), Handler)
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        print(f"PORT={server.server_address[1]}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
