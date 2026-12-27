"""Automatic updates: a helper installs a newer build offered by the coordinator."""

import shutil
import subprocess

import pytest

from conftest import IS_LINUX, Helper, binary, wait_for

pytestmark = pytest.mark.skipif(not IS_LINUX, reason="self-update by exec is tested on Linux")

NEW_VERSION = "9.9.9"


def helper_view(coordinator, name):
    return next((h for h in coordinator.state()["helpers"] if h["name"] == name), None)


def reported_version(coordinator, name):
    h = helper_view(coordinator, name)
    return h and h["version"]


def test_helper_updates_itself(farm, bin_dir, tmp_path):
    real = binary(bin_dir, "corefarm-helper")
    # The "new release": the same helper, reporting a higher version
    # (COREFARM_VERSION_OVERRIDE exists for this test only).
    release = tmp_path / "release"
    release.mkdir()
    new = release / "corefarm-helper"
    new.write_text(f'#!/bin/sh\nCOREFARM_VERSION_OVERRIDE={NEW_VERSION} exec "{real}" "$@"\n')
    new.chmod(0o755)
    updates = tmp_path / "updates"
    subprocess.run([binary(bin_dir, "corefarm-coordinator"), "update", "add", str(new), "--version", NEW_VERSION,
                    "--update-dir", str(updates)], check=True, capture_output=True, text=True)

    c = farm.coord(extra=["--update-dir", str(updates)])
    latest = c.api("/api/update/latest")
    assert latest[0] == 200, latest
    assert latest[1]["version"] == NEW_VERSION

    # The helper runs from a copy, which the update replaces.
    exe_dir = tmp_path / "bin"
    exe_dir.mkdir()
    exe = exe_dir / "corefarm-helper"
    shutil.copy2(real, exe)
    h = Helper(exe_dir, tmp_path / "h", sandbox=False, extra=["--coordinator", c.addr, "--name", "upd"])
    farm.helpers.append(h)

    wait_for(lambda: reported_version(c, "upd") == NEW_VERSION, "helper to update and report 9.9.9", timeout=60)
    wait_for(lambda: (v := helper_view(c, "upd")) and v["online"] and v["offered"], "helper to register again")
    assert "update: restarting as 9.9.9" in h.text(), farm.logs()
    assert exe.read_text().startswith("#!/bin/sh"), "the executable was replaced"
    assert h.alive
    assert helper_view(c, "upd")["update"] is None, "nothing left to install"
    assert c.state()["update"]["offered"][0]["version"] == NEW_VERSION
