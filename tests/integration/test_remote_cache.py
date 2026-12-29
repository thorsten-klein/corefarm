"""Shared result cache: `corefarm cache serve` plus clients with separate local caches."""

import re
import subprocess
import urllib.error
import urllib.request

import pytest

from conftest import NSRC, Proc, app_output, binary, free_port, wait_for

READ_TOKEN = "dev-token-123"
WRITE_TOKEN = "ci-token-456"


class CacheServer(Proc):
    def __init__(self, bin_dir, root, tls=None):
        root.mkdir(parents=True, exist_ok=True)
        (root / "read.tokens").write_text(f"# developers\n{READ_TOKEN}\n")
        (root / "write.tokens").write_text(f"{WRITE_TOKEN}\n")
        self.dir = root / "entries"
        argv = [binary(bin_dir, "corefarm"), "cache", "serve", "--listen", "127.0.0.1:0", "--dir", str(self.dir),
                "--read-token-file", str(root / "read.tokens"), "--write-token-file", str(root / "write.tokens")]
        if tls:
            argv += ["--tls", str(tls)]
        super().__init__("cache-server", argv, root / "server.log")
        m = wait_for(lambda: re.search(r"listening on (\S+)", self.text()) or not self.alive, "cache server")
        assert self.alive, self.text()
        self.addr = m.group(1)
        self.url = f"{'https' if tls else 'http'}://{self.addr}"

    def entries(self):
        return [p for p in self.dir.rglob("*") if p.is_file() and not p.name.startswith(".tmp")]

    def request(self, method, path, token=None, data=None):
        req = urllib.request.Request(f"{self.url}{path}", method=method, data=data)
        if token:
            req.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, r.read()
        except urllib.error.HTTPError as e:
            return e.code, e.read()


@pytest.fixture
def server(bin_dir, tmp_path):
    s = CacheServer(bin_dir, tmp_path / "srv")
    yield s
    s.stop()


@pytest.fixture
def local_farm(farm, needs_make):
    farm.start(local_slots=4)
    return farm


def client_env(tmp_path, name, url, token=None, read_only=False):
    env = {"COREFARM_CACHE": "1", "COREFARM_CACHE_DIR": str(tmp_path / name), "COREFARM_CACHE_REMOTE": url}
    if token:
        env["COREFARM_CACHE_TOKEN"] = token
    if read_only:
        env["COREFARM_CACHE_REMOTE_READ_ONLY"] = "1"
    return env


def stats(farm, project, env):
    return farm.run([farm.wrapper(), "cache", "stats"], cwd=project, **env).stdout


def rebuild(farm, project, **env):
    farm.make(project, "clean", **env)
    return farm.make(project, **env)


def test_second_machine_hits_the_shared_cache(local_farm, project, reference_output, server, tmp_path):
    ci = client_env(tmp_path, "ci-cache", server.url, WRITE_TOKEN)
    dev = client_env(tmp_path, "dev-cache", server.url, READ_TOKEN, read_only=True)

    local_farm.make(project, **ci)
    assert len(server.entries()) == NSRC, server.text()
    assert f"uploads:   {NSRC}" in stats(local_farm, project, ci)

    # A different local cache: everything comes from the server.
    rebuild(local_farm, project, **dev)
    assert app_output(project) == reference_output
    assert len(local_farm.daemon.lines("cached")) == NSRC, local_farm.logs()
    s = stats(local_farm, project, dev)
    assert f"hits:      0 local, {NSRC} shared" in s, s
    assert "(read-only)" in s
    assert f"entries:   {NSRC}" in s, "shared hits are kept locally"

    # Next time the local copy answers, without asking the server.
    gets = server.text().count(" GET ")
    rebuild(local_farm, project, **dev)
    assert f"hits:      {NSRC} local, {NSRC} shared" in stats(local_farm, project, dev)
    assert server.text().count(" GET ") == gets


def test_read_token_cannot_upload(local_farm, project, server, tmp_path):
    # Read token, but not configured read-only: uploads are refused.
    env = client_env(tmp_path, "c", server.url, READ_TOKEN)
    local_farm.make(project, **env)
    assert server.entries() == []
    assert server.text().count(" 403 ") == NSRC, server.text()
    s = stats(local_farm, project, env)
    assert f"errors:    {NSRC}" in s, s

    # Read-only clients don't even try.
    env = client_env(tmp_path, "c2", server.url, READ_TOKEN, read_only=True)
    puts = server.text().count(" PUT ")
    rebuild(local_farm, project, **env)
    assert server.text().count(" PUT ") == puts
    assert "uploads:   0" in stats(local_farm, project, env)


def test_tokens_are_required(server):
    key = "ab" * 32
    assert server.request("GET", f"/v1/{key}")[0] == 401
    assert server.request("GET", f"/v1/{key}", token="wrong")[0] == 401
    assert server.request("GET", f"/v1/{key}", token=READ_TOKEN)[0] == 404
    assert server.request("PUT", f"/v1/{key}", data=b"x")[0] == 401
    assert server.request("PUT", f"/v1/{key}", token=READ_TOKEN, data=b"x")[0] == 403
    assert server.request("PUT", f"/v1/{key}", token=WRITE_TOKEN, data=b"entry")[0] == 201
    assert server.request("GET", f"/v1/{key}", token=READ_TOKEN) == (200, b"entry")
    assert server.request("GET", "/v1/not-a-key", token=READ_TOKEN)[0] == 400
    assert server.request("GET", "/health")[0] == 200


def test_build_without_token_gets_no_hits(local_farm, project, server, tmp_path):
    local_farm.make(project, **client_env(tmp_path, "ci", server.url, WRITE_TOKEN))
    anon = client_env(tmp_path, "anon", server.url, read_only=True)
    rebuild(local_farm, project, **anon)
    assert not local_farm.daemon.lines("cached")
    # Refusals aren't outages: each lookup asked, and each got 401.
    assert f"errors:    {NSRC}" in stats(local_farm, project, anon)
    assert server.text().count(" 401 ") == NSRC


def test_server_down_does_not_break_the_build(local_farm, project, reference_output, tmp_path):
    env = client_env(tmp_path, "c", f"http://127.0.0.1:{free_port()}", WRITE_TOKEN)
    local_farm.make(project, **env)
    assert app_output(project) == reference_output
    s = stats(local_farm, project, env)
    # After the first failure the server is left alone for a while.
    assert "errors:    1" in s, s
    assert f"entries:   {NSRC}" in s, "the local cache still works"
    rebuild(local_farm, project, **env)
    assert len(local_farm.daemon.lines("cached")) == NSRC


def test_https_server(bin_dir, local_farm, project, tmp_path):
    certs = tmp_path / "certs"
    subprocess.run([binary(bin_dir, "corefarm"), "certs", "init", str(certs)], check=True, capture_output=True)
    s = CacheServer(bin_dir, tmp_path / "tls-srv", tls=certs)
    try:
        assert "tls: yes" in s.text()
        ci = dict(client_env(tmp_path, "ci", s.url, WRITE_TOKEN), COREFARM_CACHE_REMOTE_CA=str(certs / "ca.pem"))
        local_farm.make(project, **ci)
        assert len(s.entries()) == NSRC, s.text()
        dev = dict(client_env(tmp_path, "dev", s.url, READ_TOKEN, True), COREFARM_CACHE_REMOTE_CA=str(certs / "ca.pem"))
        rebuild(local_farm, project, **dev)
        assert len(local_farm.daemon.lines("cached")) == NSRC, s.text()

        # A CA that didn't sign the server: no connection, plain local build.
        other = tmp_path / "other"
        subprocess.run([binary(bin_dir, "corefarm"), "certs", "init", str(other)], check=True, capture_output=True)
        foreign = dict(client_env(tmp_path, "f", s.url, READ_TOKEN, True), COREFARM_CACHE_REMOTE_CA=str(other / "ca.pem"))
        rebuild(local_farm, project, **foreign)
        assert "hits:      0 local, 0 shared" in stats(local_farm, project, foreign)
    finally:
        s.stop()
