"""The protocol helpers that both sides of the shared queue use."""
import pytest

import shared_queue as sq


def test_pairing_code_round_trips_and_rejects_garbage():
    code = sq.encode_code("a/b", "Home", "tillmann", sq.new_secret())
    assert code.startswith("dwpeer1.") and "=" not in code
    assert sq.decode_code(" " + code + "\n")["peer"] == "tillmann"
    for bad in ("", "dwpeer1.", "dwpeer1.!!", "x" + code, sq.encode_code("not a repo", "h", "p", "s"), sq.encode_code("a/b", "h", "Bad Id", "s")):
        with pytest.raises(ValueError):
            sq.decode_code(bad)


def test_signature_covers_every_field_and_refuses_line_breaks():
    msg = sq.plate_message("p", "a1b2c3d4e5f6", "x.gcode.3mf", sq.sha256_hex(b"x"), "S1", "Cube")
    sig = sq.sign("secret", msg)
    assert sq.verify("secret", msg, sig) and not sq.verify("other", msg, sig) and not sq.verify("secret", msg, None)
    assert not sq.verify("secret", sq.plate_message("p", "a1b2c3d4e5f6", "x.gcode.3mf", sq.sha256_hex(b"x"), "S1", "Cub"), sig)
    assert sq.request_message("p", "r", "cancel", "j", None, 5) == "request\np\nr\ncancel\nj\n\n5"
    with pytest.raises(ValueError):
        sq.plate_message("p", "f", "n", "h", "S", "a\nb")
