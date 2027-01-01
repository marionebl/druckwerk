"""The protocol helpers that both sides of the shared queue use."""
import hashlib

import pytest

from rustlink import call


def test_pairing_code_round_trips_and_rejects_garbage():
    code = call("peers.encode_code", "a/b", "Home", "tillmann", call("peers.new_secret"))
    assert code.startswith("dwpeer1.") and "=" not in code
    assert call("peers.decode_code", " " + code + "\n")["peer"] == "tillmann"
    for bad in ("", "dwpeer1.", "dwpeer1.!!", "x" + code, call("peers.encode_code", "not a repo", "h", "p", "s"), call("peers.encode_code", "a/b", "h", "Bad Id", "s")):
        with pytest.raises(ValueError):
            call("peers.decode_code", bad)


def test_signature_covers_every_field_and_refuses_line_breaks():
    msg = call("peers.plate_message", "p", "a1b2c3d4e5f6", "x.gcode.3mf", hashlib.sha256(b"x").hexdigest(), "S1", "Cube")
    sig = call("peers.sign", "secret", msg)
    assert call("peers.verify", "secret", msg, sig) and not call("peers.verify", "other", msg, sig) and not call("peers.verify", "secret", msg, None)
    assert not call("peers.verify", "secret", call("peers.plate_message", "p", "a1b2c3d4e5f6", "x.gcode.3mf", hashlib.sha256(b"x").hexdigest(), "S1", "Cub"), sig)
    assert call("peers.request_message", "p", "r", "cancel", "j", None, 5) == "request\np\nr\ncancel\nj\n\n5"
    with pytest.raises(ValueError):
        call("peers.plate_message", "p", "f", "n", "h", "S", "a\nb")
