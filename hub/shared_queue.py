"""Shared queue protocol helpers (hub/SHARED_QUEUE.md), used by the host and the peer side.

The HMAC key is the secret text as it appears in the pairing code (its UTF-8 bytes), so both sides need no decoding step.
"""
import base64
import hashlib
import hmac
import json
import re
import secrets

PREFIX = "dwpeer1."
PEER_ID = re.compile(r"[a-z0-9-]{1,32}")
REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
HEX12 = re.compile(r"[0-9a-f]{12}")


def new_secret():
    return base64.urlsafe_b64encode(secrets.token_bytes(32)).decode().rstrip("=")


def encode_code(repo, host, peer, secret):
    raw = json.dumps({"repo": repo, "host": host, "peer": peer, "secret": secret}, separators=(",", ":")).encode()
    return PREFIX + base64.urlsafe_b64encode(raw).decode().rstrip("=")


def decode_code(code):
    """{"repo", "host", "peer", "secret"} from a pairing code; ValueError when it is not a valid one."""
    code = str(code or "").strip()
    try:
        if not code.startswith(PREFIX):
            raise ValueError
        body = code[len(PREFIX):]
        d = json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))
        out = {k: d[k] for k in ("repo", "host", "peer", "secret")}
        if not all(isinstance(v, str) for v in out.values()) or not REPO.fullmatch(out["repo"]) \
                or not PEER_ID.fullmatch(out["peer"]) or not out["secret"]:
            raise ValueError
        return out
    except (ValueError, KeyError, TypeError):
        raise ValueError("not a valid Druckwerk pairing code")


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def message(*fields):
    """The signed text: fields joined with a newline, so a field may not contain one."""
    parts = [str(f) for f in fields]
    if any("\n" in p for p in parts):
        raise ValueError("a signed field cannot contain a line break")
    return "\n".join(parts)


def plate_message(peer, folder, file, sha256, printer, name):
    return message("plate", peer, folder, file, sha256, printer or "", name or "")


def request_message(peer, rid, action, job_id, position, created_at):
    return message("request", peer, rid, action, job_id, "" if position is None else position, created_at)


def sign(secret, msg):
    return hmac.new(secret.encode(), msg.encode(), hashlib.sha256).hexdigest()


def verify(secret, msg, sig):
    return isinstance(sig, str) and hmac.compare_digest(sign(secret, msg), sig)
