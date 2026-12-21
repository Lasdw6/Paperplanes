"""Shared transport and proof primitives for the hosted and direct APIs."""

import base64
import hashlib
import http.client
import json
import re
import socket
import ssl
import time
from dataclasses import dataclass
from datetime import datetime
from urllib.parse import urlsplit
from uuid import uuid4

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, utils


SANDBOX_ID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
IDENTIFIER = r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}"
ETAG = r'"[1-9][0-9]*"'
_ERROR_CODES = {
    "invalid_request", "invalid_cursor", "invalid_api_key", "scope_required", "policy_denied", "not_found",
    "idempotency_conflict", "invalid_state", "sandbox_gone", "revision_mismatch", "rate_limited",
    "internal_error", "service_unavailable", "deadline_exceeded", "invalid_dpop_proof",
    "use_dpop_nonce", "create_no_effect", "capacity_exhausted", "no_eligible_host", "host_unreachable",
    "account_quota_exceeded", "invalid_token", "insufficient_scope", "grant_revoked", "lease_expired",
    "result_unavailable", "guest_busy", "guest_queue_full", "guest_queue_timeout",
}


class PaperplanesError(Exception):
    def __init__(self, code: str, *, status: int | None = None, transport: str | None = None,
                 runtime_origin: str | None = None):
        self.code = code
        self.status = status
        self.transport = transport
        self.runtime_origin = runtime_origin
        message = f"Paperplanes request failed ({code})"
        if runtime_origin is not None:
            message += (f". Runtime origin {runtime_origin} needs a customer-verified pin. "
                        "Set runtime_origins or PAPERPLANES_RUNTIME_ORIGIN to the enrolled HTTPS origin")
        super().__init__(message)


def matches(pattern: str, value: object) -> bool:
    return isinstance(value, str) and re.fullmatch(pattern, value) is not None


def json_bytes(value: dict) -> bytes:
    return json.dumps(value, separators=(",", ":"), allow_nan=False).encode()


def _b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _sha256(value: bytes) -> str:
    return _b64(hashlib.sha256(value).digest())


def epoch(value: str) -> float:
    timestamp = value.replace("Z", "+00:00")
    # Python 3.10 only accepts three or six fractional digits.
    timestamp = re.sub(r"(\d{2}:\d{2}:\d{2}\.)(\d+)(?=[+-]\d{2}:\d{2}$)",
                       lambda match: match[1] + match[2][:6].ljust(6, "0"), timestamp)
    date = datetime.fromisoformat(timestamp)
    if date.utcoffset() is None:
        raise ValueError("Expected a timezone-aware timestamp")
    return date.timestamp()


class DpopKey:
    def __init__(self, private_key: ec.EllipticCurvePrivateKey):
        if not isinstance(private_key, ec.EllipticCurvePrivateKey) or not isinstance(private_key.curve, ec.SECP256R1):
            raise TypeError("DPoP requires a P-256 private key")
        self._key = private_key
        number = private_key.public_key().public_numbers()
        self._jwk = {"crv": "P-256", "kty": "EC",
                     "x": _b64(number.x.to_bytes(32, "big")), "y": _b64(number.y.to_bytes(32, "big"))}
        self.thumbprint = _sha256(json_bytes(self._jwk))

    @classmethod
    def generate(cls) -> "DpopKey":
        return cls(ec.generate_private_key(ec.SECP256R1()))

    @classmethod
    def from_pkcs8(cls, pem: bytes) -> "DpopKey":
        return cls(serialization.load_pem_private_key(pem, password=None))

    def export_pkcs8(self) -> bytes:
        return self._key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                       serialization.NoEncryption())

    def proof(self, method: str, url: str, *, token: str | None = None, nonce: str | None = None) -> str:
        claims = {"htm": method, "htu": url, "iat": int(time.time()), "jti": str(uuid4())}
        if token is not None:
            claims["ath"] = _sha256(token.encode())
        if nonce is not None:
            claims["nonce"] = nonce
        header = {"typ": "dpop+jwt", "alg": "ES256", "jwk": self._jwk}
        content = f"{_b64(json_bytes(header))}.{_b64(json_bytes(claims))}"
        r, s = utils.decode_dss_signature(self._key.sign(content.encode(), ec.ECDSA(hashes.SHA256())))
        return f"{content}.{_b64(r.to_bytes(32, 'big') + s.to_bytes(32, 'big'))}"


@dataclass(frozen=True, repr=False)
class Credential:
    token: str
    grant_id: str
    expires: int

    @classmethod
    def parse(cls, value: dict, sandbox_id: str, key: DpopKey) -> "Credential":
        try:
            token = value["access_token"]
            if value["token_type"] != "DPoP" or not matches(r"[\w-]+\.[\w-]+\.[\w-]+", token):
                raise ValueError()
            payload = token.split(".")[1]
            claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
            expires = int(epoch(value["expires_at"]))
            grant_id = claims["grant_id"]
            if (claims["cnf"]["jkt"] != key.thumbprint or claims["sub"] != sandbox_id
                    or not matches(IDENTIFIER, grant_id) or type(claims["exp"]) is not int
                    or claims["exp"] != expires or expires <= time.time()):
                raise ValueError()
        except (AttributeError, KeyError, TypeError, ValueError, OverflowError):
            raise PaperplanesError("unexpected_response") from None
        return cls(token, grant_id, expires)


@dataclass(frozen=True, repr=False)
class Response:
    status: int
    headers: dict[str, str]
    body: bytes
    control: bool

    def json(self) -> dict:
        try:
            value = json.loads(self.body)
            if isinstance(value, dict):
                return value
        except (ValueError, UnicodeError):
            pass
        raise PaperplanesError("unexpected_response", status=self.status)

    def error(self) -> PaperplanesError:
        try:
            value = self.json()
            return server_error(value.get("error") if self.control else value, self.status)
        except PaperplanesError as error:
            return error

    def expect(self, *statuses: int) -> None:
        if self.status not in statuses:
            raise self.error()


def server_error(value: object, status: int | None = None) -> PaperplanesError:
    code = value.get("code") if isinstance(value, dict) else None
    if not isinstance(code, str) or code not in _ERROR_CODES:
        code = "unexpected_response"
    return PaperplanesError(code, status=status)


def checked_origin(origin: str, *, insecure_loopback: bool = False) -> str:
    parsed = urlsplit(origin)
    if (not matches(r"https?://[A-Za-z0-9.\-\[\]:]+", origin) or not parsed.hostname
            or parsed.hostname != parsed.hostname.lower() or parsed.netloc != parsed.netloc.lower()
            or parsed.port == 0):
        raise ValueError("Supply an exact HTTP origin with no path, query, or credentials")
    if parsed.scheme != "https" and not (insecure_loopback and parsed.hostname in {"127.0.0.1", "::1", "localhost"}):
        raise ValueError("HTTPS is required")
    return origin


def unpinned_runtime_error(origin: object) -> PaperplanesError:
    if isinstance(origin, str):
        try:
            checked_origin(origin)
        except ValueError:
            pass
        else:
            return PaperplanesError("unexpected_response", runtime_origin=origin)
    return PaperplanesError("unexpected_response")


class Transport:
    def __init__(self, origin: str, ca_file: str | None = None, *, control: bool = False):
        self._origin = urlsplit(origin)
        self._tls = ssl.create_default_context(cafile=ca_file) if self._origin.scheme == "https" else None
        self._control = control

    def request(self, method: str, path: str, deadline: float,
                headers: dict[str, str], body: bytes | None = None) -> Response:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise PaperplanesError("deadline_exceeded")
        address = (self._origin.hostname, self._origin.port)
        connection = (http.client.HTTPSConnection(*address, context=self._tls, timeout=remaining) if self._tls else
                      http.client.HTTPConnection(*address, timeout=remaining))
        try:
            connection.request(method, path, body=body, headers=headers)
            response = connection.getresponse()
            # The runtime transfers at most 1 MiB per file. Leave room for JSON and pagination.
            payload = response.read(2 * 1024 * 1024 + 1)
            if len(payload) > 2 * 1024 * 1024:
                raise PaperplanesError("unexpected_response", status=response.status)
            return Response(response.status, {k.lower(): v for k, v in response.getheaders()}, payload, self._control)
        except (ConnectionError, socket.gaierror, http.client.IncompleteRead):
            raise PaperplanesError("transport_error", transport="connection") from None
        except (OSError, http.client.HTTPException, ValueError):
            raise PaperplanesError("transport_error") from None
        finally:
            connection.close()


def with_nonce(send) -> Response:
    response = send(None)
    nonce = response.headers.get("dpop-nonce")
    if response.status == 401 and nonce and response.error().code == "use_dpop_nonce":
        return send(nonce)
    return response
