"""Command line behaviour of the three binaries, without a farm."""

import subprocess
import sys

import pytest

from conftest import binary


def run(argv, **kw):
    return subprocess.run(argv, capture_output=True, text=True, **kw)


def test_versions_and_help(bin_dir):
    for name in ("corefarm", "corefarmd", "corefarm-helper", "corefarm-coordinator"):
        r = run([binary(bin_dir, name), "--version"])
        assert r.returncode == 0, r.stderr
        assert r.stdout.startswith(name), r.stdout
        r = run([binary(bin_dir, name), "--help"])
        assert r.returncode == 0, r.stderr
        assert "usage" in (r.stdout + r.stderr).lower()


def test_wrapper_without_command_fails(bin_dir):
    r = run([binary(bin_dir, "corefarm")])
    assert r.returncode != 0


def test_run_without_command_shows_usage(bin_dir):
    r = run([binary(bin_dir, "corefarm"), "run"])
    assert r.returncode != 0
    assert "corefarm run" in r.stderr


def test_wrapper_without_daemon_runs_locally(bin_dir, tmp_path):
    src = tmp_path / "a.c"
    src.write_text("int main(void) { return 0; }\n")
    env = {"PATH": "/usr/bin:/bin", "COREFARM_SOCKET": str(tmp_path / "missing.sock"), "COREFARM_VERBOSE": "1",
           "COREFARM_AUTOSTART": "0"}
    r = run([binary(bin_dir, "corefarm"), "cc", "-c", "a.c", "-o", "a.o"], cwd=tmp_path, env=env)
    assert r.returncode == 0, r.stderr
    assert (tmp_path / "a.o").exists()
    assert "running locally" in r.stderr


def test_non_compiler_passes_through(bin_dir, tmp_path):
    env = {"PATH": "/usr/bin:/bin", "COREFARM_SOCKET": str(tmp_path / "missing.sock"), "COREFARM_AUTOSTART": "0"}
    r = run([binary(bin_dir, "corefarm"), "sh", "-c", "echo out; echo err >&2; exit 7"], env=env)
    assert (r.returncode, r.stdout, r.stderr) == (7, "out\n", "err\n")


def test_certs_init_refuses_to_overwrite(bin_dir, tmp_path):
    d = tmp_path / "certs"
    r = run([binary(bin_dir, "corefarm"), "certs", "init", str(d)])
    assert r.returncode == 0, r.stderr
    names = sorted(p.name for p in d.iterdir() if p.is_file())
    assert names == ["ca.key", "ca.pem", "helper.key", "helper.pem", "initiator.key", "initiator.pem"], names
    assert len(list((d / "issued").glob("*.pem"))) == 2, "issued certificates are recorded"
    for key in d.glob("*.key"):
        assert key.stat().st_mode & 0o077 == 0, f"{key} is readable by others"
    before = (d / "ca.pem").read_bytes()
    r = run([binary(bin_dir, "corefarm"), "certs", "init", str(d)])
    assert r.returncode != 0
    assert (d / "ca.pem").read_bytes() == before


@pytest.mark.skipif(sys.platform != "linux", reason="the interception library is Linux only")
def test_shim_needs_no_glibc_version(bin_dir, tmp_path):
    """The library loads into build tools of any glibc or musl."""
    env = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "XDG_CACHE_HOME": str(tmp_path / "cache"),
           "COREFARM_SOCKET": str(tmp_path / "missing.sock"), "COREFARM_AUTOSTART": "0"}
    r = run([binary(bin_dir, "corefarm"), "run", "--", "true"], cwd=tmp_path, env=env)
    assert r.returncode == 0, r.stderr
    (shim,) = (tmp_path / "cache" / "corefarm").glob("libcorefarm_shim-*.so")
    data = shim.read_bytes()
    assert b"GLIBC_" not in data
    assert b"_chk" not in data
