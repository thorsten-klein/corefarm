"""`corefarm run` (LD_PRELOAD interception) and mutual TLS between daemon and helpers."""

import subprocess

import pytest

from conftest import IS_LINUX, NSRC, app_output, binary


@pytest.fixture
def needs_linux():
    if not IS_LINUX:
        pytest.skip("interception is Linux only")


def test_run_intercepts_plain_make(farm, project, reference_output, needs_linux, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    # Plain `make`: CC is the default `cc`, found and intercepted by the shim.
    farm.make(project, intercept=True)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()


def test_run_with_exec_mode(farm, home_project, reference_output, needs_sandbox, needs_make):
    farm.helper()
    farm.start()
    farm.make(home_project, intercept=True)
    assert app_output(home_project) == reference_output
    assert len(farm.daemon.jobs("exec")) == NSRC, farm.logs()


def test_run_intercept_list_limits_interception(farm, project, needs_linux, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    # Only C++ compiles are intercepted.
    farm.run([farm.wrapper(), "run", "--intercept", "g++,c++", "--", "make", "-s", "-j4"], cwd=project)
    remote = farm.daemon.lines("remote")
    assert len(remote) == 1, farm.logs()
    assert "shape.cpp" in remote[0]


def test_run_propagates_exit_status(farm, project, needs_linux):
    farm.start(local_slots=1)
    r = farm.run([farm.wrapper(), "run", "--", "sh", "-c", "exit 5"], cwd=project, check=False)
    assert r.returncode == 5


def test_tls_build(farm, project, reference_output, needs_make):
    certs = farm.root / "certs"
    subprocess.run([binary(farm.bin_dir, "corefarm"), "certs", "init", str(certs)], check=True, capture_output=True)
    h = farm.helper(sandbox=False, tls=certs)
    assert "tls: yes" in h.text()
    farm.start(tls=certs)
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()


def test_plaintext_daemon_cannot_use_tls_helper(farm, project, reference_output, needs_make):
    certs = farm.root / "certs"
    subprocess.run([binary(farm.bin_dir, "corefarm"), "certs", "init", str(certs)], check=True, capture_output=True)
    farm.helper(sandbox=False, tls=certs)
    farm.start()
    farm.make(project)
    assert app_output(project) == reference_output
    assert not farm.daemon.lines("remote")


def test_foreign_ca_is_rejected(farm, project, reference_output, needs_make):
    ours, theirs = farm.root / "ours", farm.root / "theirs"
    for d in (ours, theirs):
        subprocess.run([binary(farm.bin_dir, "corefarm"), "certs", "init", str(d)], check=True, capture_output=True)
    farm.helper(sandbox=False, tls=ours)
    farm.start(tls=theirs)
    farm.make(project)
    assert app_output(project) == reference_output
    assert not farm.daemon.lines("remote")
