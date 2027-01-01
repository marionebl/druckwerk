"""An empty HUB_INGRESS_IPS must not turn every network client into a trusted ingress gateway."""
import pytest

from hubfakes import ADMIN


@pytest.mark.parametrize("value", ["", ",", " , "])
def test_an_empty_list_trusts_only_the_default_address(hub, value):
    hub.restart(HUB_INGRESS_IPS=value)  # the test client connects from 127.0.0.1
    assert hub.req("GET", "/api/me", user=ADMIN)[0] == 401


def test_each_listed_address_is_trusted(hub):
    hub.restart(HUB_INGRESS_IPS="10.0.0.1, 127.0.0.1")
    assert hub.req("GET", "/api/me", user=ADMIN)[0] == 200
