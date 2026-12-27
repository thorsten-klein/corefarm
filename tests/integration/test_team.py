"""Team and CI setup: certificates per person, join bundles, revocation, base directories."""

import os
import shutil
import socket
import ssl
import subprocess
import tarfile

import pytest

from conftest import NSRC, app_output, binary, copy_sample
from test_remote_cache import CacheServer

HELP_COMMANDS = [
    ["corefarmd", "gen-certs", "--help"],
    ["corefarm", "certs", "init", "--help"],
    ["corefarm", "certs", "issue", "--help"],
    ["corefarm", "certs", "bundle", "--help"],
    ["corefarm", "cache", "clear", "--help"],
    ["corefarm-coordinator", "gen-token", "--help"],
]


def certs(bin_dir, *args, check=True):
    r = subprocess.run([binary(bin_dir, "corefarm"), "certs", *map(str, args)], capture_output=True, text=True)
    if check:
        assert r.returncode == 0, r.stderr
    return r


@pytest.fixture
def ca(bin_dir, tmp_path):
    d = tmp_path / "ca"
    certs(bin_dir, "init", d)
    return d


@pytest.mark.parametrize("argv", HELP_COMMANDS, ids=lambda a: " ".join(a))
def test_help_creates_no_files(bin_dir, tmp_path, argv):
    cwd = tmp_path / "cwd"
    cwd.mkdir()
    r = subprocess.run([binary(bin_dir, argv[0]), *argv[1:]], cwd=cwd, capture_output=True, text=True,
                       stdin=subprocess.DEVNULL, env=dict(os.environ, COREFARM_CACHE_DIR=str(tmp_path / "c")))
    assert r.returncode == 0, r.stderr
    assert "usage" in r.stdout
    assert not list(cwd.iterdir())


def test_option_is_not_a_directory(bin_dir, tmp_path):
    r = subprocess.run([binary(bin_dir, "corefarmd"), "gen-certs", "-x"], cwd=tmp_path, capture_output=True,
                       text=True)
    assert r.returncode != 0
    assert not list(tmp_path.iterdir())


def test_issue_list_and_bundle(bin_dir, ca, tmp_path):
    r = certs(bin_dir, "issue", "--ca", ca, "--role", "helper", "--name", "cachebox", "--san", "cache.example.com",
              "--san", "127.0.0.1")
    assert "corefarm-helper, cache.example.com, 127.0.0.1" in r.stdout
    assert (ca / "cachebox" / "helper.pem").is_file()

    bundle = tmp_path / "alice.tar"
    certs(bin_dir, "bundle", "--ca", ca, "--name", "alice", "--coordinator", "coord:7690",
          "--cache", "https://cache.example.com:7710", "-o", bundle)
    with tarfile.open(bundle) as t:
        assert t.getnames() == ["ca.pem", "initiator.pem", "initiator.key", "config.toml"]
        assert t.getmember("initiator.key").mode == 0o600
        config = t.extractfile("config.toml").read().decode()
    assert 'coordinator = ["coord:7690"]' in config
    assert 'remote = "https://cache.example.com:7710"' in config

    listing = certs(bin_dir, "list", ca).stdout
    for name in ("alice", "cachebox", "helper", "initiator"):
        assert name in listing
    certs(bin_dir, "revoke", "--ca", ca, "alice")
    alice = next(l for l in certs(bin_dir, "list", ca).stdout.splitlines() if l.startswith("alice"))
    assert alice.endswith("revoked")


def test_second_initiator_connects_and_revocation_locks_it_out(farm, ca, project, reference_output, needs_make):
    alice = farm.root / "alice"
    certs(farm.bin_dir, "issue", "--ca", ca, "--role", "initiator", "--name", "alice", "--out", alice)
    h = farm.helper(sandbox=False, tls=ca)
    farm.start(tls=alice)
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()
    assert "alice (initiator)" in h.text(), "helper logs show who sent the job"

    # The helper's TLS directory is the CA directory here, so it sees the
    # new revoked.txt at once.
    certs(farm.bin_dir, "revoke", "--ca", ca, "alice")
    farm.make(project, "clean")
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, "no remote job after the revocation"


def cert_request(addr, client_dir, ca_pem, path):
    """GET over TLS with a client certificate; returns the status line."""
    ctx = ssl.create_default_context(cafile=str(ca_pem))
    if client_dir:
        ctx.load_cert_chain(str(client_dir / "initiator.pem"), str(client_dir / "initiator.key"))
    host, port = addr.rsplit(":", 1)
    with socket.create_connection((host, int(port)), timeout=10) as raw:
        with ctx.wrap_socket(raw, server_hostname="corefarm-helper") as s:
            s.sendall(f"GET {path} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
            return s.recv(64).decode().split("\r\n")[0]


def test_cache_server_accepts_certificates_and_refuses_revoked_ones(bin_dir, ca, tmp_path):
    alice = tmp_path / "alice"
    certs(bin_dir, "issue", "--ca", ca, "--role", "initiator", "--name", "alice", "--out", alice)
    s = CacheServer(bin_dir, tmp_path / "srv", tls=ca)
    try:
        key = "ab" * 32
        # Without a certificate (token clients) the handshake works; no token: 401.
        assert cert_request(s.addr, None, ca / "ca.pem", f"/v1/{key}").startswith("HTTP/1.1 401")
        # Reading needs a token, but alice's certificate stands in for one.
        assert cert_request(s.addr, alice, ca / "ca.pem", f"/v1/{key}").startswith("HTTP/1.1 404")
        assert "alice (initiator)" in s.text()
        certs(bin_dir, "revoke", "--ca", ca, "alice")
        with pytest.raises((ssl.SSLError, ConnectionError)):
            cert_request(s.addr, alice, ca / "ca.pem", f"/v1/{key}")
    finally:
        s.stop()


def build_checkout(farm, root, cache_dir, base_dir=None):
    """Builds a fresh copy of the sample at `root` with absolute include paths, like CMake."""
    proj = copy_sample(root / "ws")
    env = {"COREFARM_CACHE": "1", "COREFARM_CACHE_DIR": str(cache_dir)}
    if base_dir:
        env["COREFARM_CACHE_BASEDIR"] = str(base_dir)
    cppflags = f"CPPFLAGS=-I{proj}/include -DGREETING='\"hello from corefarm\"'"
    farm.make(proj, cppflags, **env)
    return proj


def cached_after(farm, build):
    before = len(farm.daemon.lines("cached"))
    proj = build()
    return proj, len(farm.daemon.lines("cached")) - before


def test_base_dir_shares_hits_across_checkouts(farm, tmp_path, reference_output, needs_make):
    if not shutil.which("gcc"):
        pytest.skip("needs gcc")
    farm.start(local_slots=4)
    # The sample builds with -g: debug info records the paths.
    plain = tmp_path / "plain-cache"
    build_checkout(farm, tmp_path / "a", plain)
    _, hits = cached_after(farm, lambda: build_checkout(farm, tmp_path / "b", plain))
    assert hits == 0, "without base_dir another checkout path misses"

    shared = tmp_path / "shared-cache"
    first = build_checkout(farm, tmp_path / "c", shared, base_dir=tmp_path / "c")
    second, hits = cached_after(farm, lambda: build_checkout(farm, tmp_path / "d", shared, tmp_path / "d"))
    assert hits == NSRC, farm.logs()
    assert app_output(second) == reference_output
    # Hits are the same objects as fresh compiles: no absolute checkout path inside.
    obj = (first / "build" / "math.o").read_bytes()
    assert str(first).encode() not in obj
    assert (second / "build" / "math.o").read_bytes() == obj
