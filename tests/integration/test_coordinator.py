"""Coordinator: helper discovery, runtime settings, schedules and the build monitor."""

import os
import subprocess

import pytest

from conftest import NSRC, app_output, binary, wait_for


@pytest.fixture
def coord_farm(farm, needs_make):
    """A coordinator, two helpers registered with it, and a daemon that only
    knows the coordinator."""
    c = farm.coord()
    farm.helper(sandbox=False, slots=2, extra=["--coordinator", c.addr, "--name", "alpha"])
    farm.helper(sandbox=False, slots=2, extra=["--coordinator", c.addr, "--name", "beta"])
    wait_for(lambda: sum(h["offered"] for h in c.state()["helpers"]) == 2, "helpers to register")
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: farm.daemon.text().count("(from coordinator)") == 2, "daemon to learn helpers")
    return farm


def helper(state, name):
    return next(h for h in state["helpers"] if h["name"] == name)


def test_daemon_discovers_helpers_and_reports_jobs(coord_farm, project, reference_output):
    c = coord_farm.coordinator
    coord_farm.make(project)
    assert app_output(project) == reference_output
    assert len(coord_farm.daemon.jobs("compile")) == NSRC, coord_farm.logs()

    st = wait_for(lambda: (s := c.state())["totals"]["jobs"] >= NSRC and s, "job reports")
    assert st["totals"]["remote"] == NSRC
    assert len(st["builds"]) == 1
    assert st["builds"][0]["remote"] == NSRC
    assert sum(h["jobs_done"] for h in st["helpers"]) == NSRC
    assert st["initiators"][0]["online"]
    assert {j["label"] for j in st["jobs"]} == {p.relative_to(project).as_posix() for p in (project / "src").iterdir()}


def test_disabling_a_helper_in_the_ui(coord_farm, project):
    c = coord_farm.coordinator
    status, _ = c.api("/api/helpers/alpha", {"enabled": False})
    assert status == 200
    wait_for(lambda: "no longer offered" in coord_farm.daemon.text(), "daemon to drop alpha")
    wait_for(lambda: "disabled in the coordinator" in coord_farm.helpers[0].text(), "helper to pause")
    coord_farm.make(project)
    alpha = coord_farm.helpers[0].addr
    assert not [l for l in coord_farm.daemon.lines("remote") if alpha in l], coord_farm.logs()
    assert helper(c.state(), "alpha")["status"] == "disabled"

    # Settings survive a coordinator restart.
    assert '"enabled": false' in (coord_farm.root / "coord" / "coordinator.json").read_text()


def test_changing_donated_slots_at_runtime(coord_farm):
    c = coord_farm.coordinator
    assert c.api("/api/helpers/beta", {"slots": 1})[0] == 200
    wait_for(lambda: helper(c.state(), "beta")["slots"] == 1, "beta to offer 1 slot")
    wait_for(lambda: "slots: 1" in coord_farm.helpers[1].text(), "helper to apply")
    assert c.api("/api/helpers/beta", {"slots": None})[0] == 200
    assert c.api("/api/helpers/beta", {"comment": "4th floor"})[1]["comment"] == "4th floor"
    wait_for(lambda: helper(c.state(), "beta")["slots"] == 2, "beta back to its own 2 slots")


def test_api_rejects_requests_without_header(coord_farm):
    c = coord_farm.coordinator
    assert c.api("/api/helpers/alpha", {"enabled": False}, header=False)[0] == 403
    assert helper(c.state(), "alpha")["settings"]["enabled"]
    assert c.api("/api/helpers/nobody", {"enabled": False})[0] == 404
    assert c.api("/api/settings", {"max_load": -2})[0] == 400


def test_ui_page_is_served(coord_farm):
    import urllib.request
    with urllib.request.urlopen(f"http://{coord_farm.coordinator.ui}/", timeout=10) as r:
        page = r.read().decode()
        assert r.headers["X-Frame-Options"] == "DENY"
    assert "corefarm coordinator" in page.lower() or "coordinator" in page


def test_helper_outside_schedule_is_not_used(farm, project, reference_output, needs_make):
    c = farm.coord()
    # A window that starts in two hours, so it doesn't include now.
    import datetime
    now = datetime.datetime.now()
    start = (now + datetime.timedelta(hours=2)).strftime("%H:%M")
    end = (now + datetime.timedelta(hours=3)).strftime("%H:%M")
    h = farm.helper(sandbox=False, extra=["--coordinator", c.addr, "--name", "night", "--schedule", f"{start}-{end}"])
    wait_for(lambda: "paused: outside the schedule" in h.text(), "helper to pause")
    wait_for(lambda: c.state()["helpers"] and "outside the schedule" in c.state()["helpers"][0]["status"],
             "coordinator to see the pause")
    farm.start(static_helpers=False, coordinator=c.addr)
    farm.make(project)
    assert app_output(project) == reference_output
    assert not farm.daemon.lines("remote")


def test_paused_static_helper_rejects_and_is_skipped(farm, project, reference_output, needs_make):
    import datetime
    now = datetime.datetime.now()
    window = f"{(now + datetime.timedelta(hours=2)):%H:%M}-{(now + datetime.timedelta(hours=3)):%H:%M}"
    h = farm.helper(sandbox=False, extra=["--schedule", window])
    wait_for(lambda: "paused" in h.text(), "helper to pause")
    farm.start()
    farm.make(project)
    assert app_output(project) == reference_output
    falls = farm.daemon.lines("fallback")
    # The first rejection marks the helper down; later jobs don't even try it.
    assert 1 <= len(falls) < NSRC, farm.logs()
    assert "paused: outside the schedule" in falls[0]


def test_max_remote_per_initiator(coord_farm, project):
    c = coord_farm.coordinator
    assert c.api("/api/settings", {"max_remote_per_initiator": 1})[0] == 200
    coord_farm.make(project)
    # The limit itself is covered by the scheduler's unit tests; here: the
    # setting is stored and builds still work under it.
    assert c.state()["settings"]["max_remote_per_initiator"] == 1
    assert len(coord_farm.daemon.lines("remote")) == NSRC


def test_coordinator_with_tls(farm, project, reference_output, needs_make):
    certs = farm.root / "certs"
    subprocess.run([binary(farm.bin_dir, "corefarm"), "certs", "init", str(certs)], check=True, capture_output=True)
    c = farm.coord(tls=certs)
    farm.helper(sandbox=False, tls=certs, extra=["--coordinator", c.addr, "--name", "secure"])
    wait_for(lambda: c.state()["helpers"] and c.state()["helpers"][0]["offered"], "TLS helper to register")
    farm.start(static_helpers=False, coordinator=c.addr, tls=certs)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to learn the helper")
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()


def test_config_file(farm, project, tmp_path, reference_output, needs_make):
    h = farm.helper(sandbox=False)
    cfg = tmp_path / "config.toml"
    cfg.write_text(f'[daemon]\nlocal_slots = 0\nhelpers = ["{h.addr}=2"]\n')
    from conftest import Daemon
    farm.daemon = Daemon(farm.bin_dir, farm.root, [], local_slots=0, extra=["--config", str(cfg)])
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()

    bad = tmp_path / "bad.toml"
    bad.write_text("[daemon]\nlocal_slot = 3\n")
    r = subprocess.run([binary(farm.bin_dir, "corefarmd"), "--config", str(bad)], capture_output=True, text=True,
                       timeout=10)
    assert r.returncode != 0
    assert "local_slot" in r.stderr


def test_own_helper_is_only_used_without_local_slots(farm):
    c = farm.coord()
    farm.helper(sandbox=False, extra=["--coordinator", c.addr, "--name", "own"])
    farm.start(static_helpers=False, coordinator=c.addr, local_slots=1)
    wait_for(lambda: "helper own " in farm.daemon.text(), "daemon to get the helper")
    assert "runs on this machine: not used" in farm.daemon.text()
    assert "(from coordinator)" not in farm.daemon.text()
    # The first machine of a farm: no problem, only nobody else there yet.
    r = subprocess.run([binary(farm.bin_dir, "corefarm"), "doctor"], capture_output=True, text=True, timeout=60,
                       env=dict(os.environ, COREFARM_SOCKET=farm.daemon.endpoint))
    assert "only offers the helper on this machine" in r.stdout, r.stdout
    assert "every job runs locally\n" not in r.stdout
    farm.daemon.stop()

    farm.start(static_helpers=False, coordinator=c.addr, local_slots=0)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to use the helper")
    assert "not used" not in farm.daemon.text()
