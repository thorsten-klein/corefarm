"""Local control of a running helper: `corefarm-helper status`, `pause` and `resume`."""

import os
import subprocess
import sys

import pytest

from conftest import app_output, binary, wait_for


def ctl(farm, helper_index, *args, check=True):
    """Runs `corefarm-helper <args>` against one of the farm's helpers."""
    workdir = farm.root / f"h{helper_index}"
    r = subprocess.run([binary(farm.bin_dir, "corefarm-helper"), *args, "--workdir", str(workdir)],
                       capture_output=True, text=True, timeout=30)
    if check:
        assert r.returncode == 0, f"{args}: {r.stdout}{r.stderr}"
    return r


def test_status(farm):
    h = farm.helper(sandbox=False, slots=3)
    wait_for(lambda: "control endpoint:" in h.text(), "control endpoint")
    out = ctl(farm, 0, "status").stdout
    assert f"listening on {h.addr}" in out
    assert "state:       accepting jobs" in out
    assert "slots:       0 of 3 busy" in out
    assert "coordinator: none" in out
    if os.name != "nt":
        sock = farm.root / "h0" / "control.sock"
        assert oct(sock.stat().st_mode & 0o777) == oct(0o600)


def test_pause_and_resume(farm, project, reference_output, needs_make):
    farm.helper(sandbox=False, slots=2)
    other = farm.helper(sandbox=False, slots=2)
    out = ctl(farm, 0, "pause", "--for", "2h").stdout
    assert out.startswith("paused for 2h00m") or out.startswith("paused for 1h59m"), out
    assert "state:       paused: local pause (" in ctl(farm, 0, "status").stdout

    # The paused helper rejects jobs; the daemon uses the other one.
    farm.start()
    farm.make(project)
    assert app_output(project) == reference_output
    remote = farm.daemon.lines("remote")
    assert remote, farm.logs()
    assert all((other.addr in l for l in remote)), farm.logs()
    assert "paused: local pause" in farm.daemon.text()

    out = ctl(farm, 0, "resume").stdout
    assert out.startswith('resumed'), out
    assert 'accepting jobs' in out, out


def test_timed_pause_ends_by_itself(farm):
    h = farm.helper(sandbox=False)
    ctl(farm, 0, "pause", "--for", "2s")
    assert "paused" in ctl(farm, 0, "status").stdout
    wait_for(lambda: "local pause ended" in h.text(), "pause to end")
    assert "accepting jobs" in ctl(farm, 0, "status").stdout


def test_pause_is_reported_to_the_coordinator(farm):
    c = farm.coord()
    farm.helper(sandbox=False, extra=["--coordinator", c.addr, "--name", "desk"])
    wait_for(lambda: c.state()["helpers"], "helper to register")
    wait_for(lambda: "(connected)" in ctl(farm, 0, "status").stdout, "status to show the coordinator")
    ctl(farm, 0, "pause")
    wait_for(lambda: "local pause" in c.state()["helpers"][0]["status"], "coordinator to see the pause")
    ctl(farm, 0, "resume")
    wait_for(lambda: "paused" not in c.state()["helpers"][0]["status"], "coordinator to see the resume")


def test_errors(farm, tmp_path):
    exe = binary(farm.bin_dir, "corefarm-helper")
    r = subprocess.run([exe, "status", "--control", str(tmp_path / "nope.sock")], capture_output=True, text=True)
    assert r.returncode != 0
    assert 'no running helper found' in r.stderr
    farm.helper(sandbox=False)
    assert "missing unit" in ctl(farm, 0, "pause", "--for", "5", check=False).stderr


@pytest.mark.skipif(sys.platform == "win32", reason="installing a service needs an elevated prompt")
@pytest.mark.parametrize("program", ["corefarm-helper", "corefarm-coordinator"])
def test_windows_service_commands_elsewhere(bin_dir, program):
    r = subprocess.run([binary(bin_dir, program), "service", "install"], capture_output=True, text=True)
    assert r.returncode != 0, r.stderr
    assert 'systemd' in r.stderr, r.stderr
    r = subprocess.run([binary(bin_dir, program), "service", "--help"], capture_output=True, text=True)
    assert r.returncode == 0
    assert f'{program} service install' in r.stdout
