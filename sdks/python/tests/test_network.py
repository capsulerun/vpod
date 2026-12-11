import pytest

from vpod import Sandbox


def network_allow_sent(mock_component, **create_options):
    sandbox = Sandbox.create(**create_options)
    sandbox.commands.run("true")
    (session,) = mock_component["sessions"].values()
    return session["network_allow"]


def test_by_default_the_guest_may_reach_any_host(mock_component):
    assert network_allow_sent(mock_component) is None


def test_true_leaves_the_network_open(mock_component):
    assert network_allow_sent(mock_component, network=True) is None


def test_an_open_dict_leaves_the_network_open(mock_component):
    assert network_allow_sent(mock_component, network={}) is None


def test_false_is_an_empty_allow_list(mock_component):
    assert network_allow_sent(mock_component, network=False) == []


def test_an_empty_allow_list_is_sent_as_empty_and_not_as_open(mock_component):
    assert network_allow_sent(mock_component, network={"allow": []}) == []


def test_entries_reach_the_engine_normalized(mock_component):
    sent = network_allow_sent(
        mock_component, network={"allow": ["PyPI.org.", "*.pythonhosted.org", "10.0.0.5"]}
    )
    assert sent == ["pypi.org", "*.pythonhosted.org", "10.0.0.5"]


def test_a_single_host_may_be_given_as_a_string(mock_component):
    assert network_allow_sent(mock_component, network={"allow": "pypi.org"}) == ["pypi.org"]


@pytest.mark.parametrize(
    "entry",
    ["https://pypi.org", "pypi.org:443", "pypi.org/simple", "", "*.", "pypi..org", "*pypi.org", 7],
)
def test_an_entry_that_is_not_a_host_name_is_refused(entry):
    with pytest.raises(ValueError, match="is not a host name"):
        Sandbox.create(network={"allow": [entry]})


def test_an_unknown_key_is_refused():
    with pytest.raises(ValueError, match="unknown keys"):
        Sandbox.create(network={"deny": ["evil.example"]})


def test_a_network_that_is_neither_bool_nor_dict_is_refused():
    with pytest.raises(TypeError, match="bool or a dict"):
        Sandbox.create(network=["pypi.org"])
