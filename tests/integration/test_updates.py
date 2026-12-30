"""Automatic updates: a helper installs a newer build offered by the coordinator."""

import functools
import http.server
import io
import json
import os
import platform
import shutil
import subprocess
import tarfile
import threading
import urllib.error
import urllib.request

import pytest

from conftest import IS_LINUX, Coordinator, Daemon, Helper, binary, free_port, wait_for

pytestmark = pytest.mark.skipif(not IS_LINUX, reason="self-update by exec is tested on Linux")

NEW_VERSION = "9.9.9"


def helper_view(coordinator, name):
    return next((h for h in coordinator.state()["helpers"] if h["name"] == name), None)


def reported_version(coordinator, name):
    h = helper_view(coordinator, name)
    return h and h["version"]


def add_release(bin_dir, tmp_path, program):
    """Offers a "new release": the same program, reporting a higher version."""
    # COREFARM_VERSION_OVERRIDE exists for these tests only.
    release = tmp_path / "release"
    release.mkdir(exist_ok=True)
    new = release / program
    new.write_text(f'#!/bin/sh\nCOREFARM_VERSION_OVERRIDE={NEW_VERSION} exec "{binary(bin_dir, program)}" "$@"\n')
    new.chmod(0o755)
    updates = tmp_path / "updates"
    subprocess.run([binary(bin_dir, "corefarm-coordinator"), "update", "add", str(new), "--version", NEW_VERSION,
                    "--update-dir", str(updates)], check=True, capture_output=True, text=True)
    return updates


def test_helper_updates_itself(farm, bin_dir, tmp_path):
    real = binary(bin_dir, "corefarm-helper")
    updates = add_release(bin_dir, tmp_path, "corefarm-helper")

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


def test_upgrade_button(farm, bin_dir, tmp_path):
    """Initiators upgrade when an admin asks for it, unless their config forbids it."""
    c = farm.coord(extra=["--update-dir", str(tmp_path / "updates")])
    daemons = {}

    def start(name, config):
        exe_dir = tmp_path / name
        exe_dir.mkdir()
        shutil.copy2(binary(bin_dir, "corefarmd"), exe_dir / "corefarmd")
        (exe_dir / "config.toml").write_text(config)
        env = dict(os.environ, USER=name, HOSTNAME="box", XDG_STATE_HOME=str(exe_dir / "state"))
        daemons[name] = Daemon(exe_dir, exe_dir, [], coordinator=c.addr, env=env,
                               extra=["--config", str(exe_dir / "config.toml")])

    def view(name):
        return next((i for i in c.state()["initiators"] if i["name"] == f"{name}@box"), {})

    try:
        start("ann", "")
        start("bob", "[daemon]\nauto_update = false\n")
        for name, why in {"ann": "has no newer version", "bob": "auto_update = false"}.items():
            wait_for(lambda n=name: view(n).get("version"), f"the version of {name}")
            status, answer = c.api(f"/api/initiators/{name}@box/upgrade", {})
            assert (status, why in str(answer)) == (409, True), answer
            assert why in view(name)["not_upgradable"]
        # A new release shows up without a new check of the agents.
        add_release(bin_dir, tmp_path, "corefarmd")
        for name in daemons:
            wait_for(lambda n=name: view(n)["update"] == NEW_VERSION, f"the offer for {name}", timeout=40)
        assert view("ann")["version"] != NEW_VERSION, "it does not upgrade on its own"
        assert view("ann")["not_upgradable"] is None
        assert c.api("/api/initiators/bob@box/upgrade", {})[0] == 409
        assert c.api("/api/initiators/ann@box/upgrade", {}) == (200, {"version": NEW_VERSION})
        assert view("ann")["upgrading"]
        wait_for(lambda: view("ann")["version"] == NEW_VERSION, "ann to upgrade", timeout=40)
        assert view("ann")["update"] is None
        assert not view("ann")["upgrading"]
        assert view("bob")["version"] != NEW_VERSION
        assert c.api("/api/initiators/nobody@box/upgrade", {})[0] == 409
        assert any("upgrade to 9.9.9" in str(e) for e in c.api("/api/audit")[1])
    finally:
        for d in daemons.values():
            d.stop()


def all_systems_package(path, version, program):
    """A package for all systems, with `program` as the coordinator."""
    target = f"{platform.machine()}-unknown-linux-musl"

    def add(tar, name, data):
        info = tarfile.TarInfo(name)
        info.size = len(data)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(data))

    inner = io.BytesIO()
    with tarfile.open(fileobj=inner, mode="w:gz") as tar:
        add(tar, f"corefarm-{version}-{target}/corefarm-coordinator", program.encode())
    with tarfile.open(path, "w:gz") as tar:
        add(tar, f"corefarm-{version}-all-systems/packages/corefarm-{version}-{target}.tar.gz", inner.getvalue())
    return path


def test_coordinator_upgrade_in_web_ui(bin_dir, tmp_path):
    real = binary(bin_dir, "corefarm-coordinator")
    script = f'#!/bin/sh\nCOREFARM_VERSION_OVERRIDE={NEW_VERSION} exec "{real}" "$@"\n'
    package = all_systems_package(tmp_path / "new.tar.gz", NEW_VERSION, script)
    ports = ["--listen", f"127.0.0.1:{free_port()}", "--ui", f"127.0.0.1:{free_port()}"]
    c = Coordinator(bin_dir, tmp_path / "c", extra=ports)

    def version():
        try:
            return c.state()["version"]
        except OSError:
            return None  # it restarts

    def send(file):
        request = urllib.request.Request(f"http://{c.ui}/api/upgrade/file", file.read_bytes(), {"X-Corefarm": "1"})
        try:
            with urllib.request.urlopen(request, timeout=30) as r:
                return r.status, json.loads(r.read())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    try:
        old = version()
        assert c.api("/api/upgrade", {"url": "file:///etc/passwd"})[0] == 400
        assert c.api("/api/upgrade", {"url": "https://example.com"}, header=False)[0] == 403
        assert c.api("/api/upgrade", {"url": "https://example.com"}, headers={"Host": "evil.example"})[0] == 403
        (tmp_path / "page.html").write_text("<html>")
        status, answer = send(tmp_path / "page.html")
        assert status == 400
        assert "need a login" in answer["error"]
        assert version() == old

        # From a link.
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=tmp_path)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as web:
            threading.Thread(target=web.serve_forever, daemon=True).start()
            status, answer = c.api("/api/upgrade", {"url": f"http://127.0.0.1:{web.server_port}/{package.name}"})
            web.shutdown()
        assert (status, answer["version"], answer["restart"]) == (200, NEW_VERSION, True), answer
        wait_for(lambda: version() == NEW_VERSION, "the new version")
        assert c.alive, "the same process"
        wait_for(lambda: "trial = false" in (tmp_path / "c" / "upgrade" / "current.toml").read_text(), "it works")
        wait_for(lambda: [o["version"] for o in c.state()["update"]["offered"]] == [NEW_VERSION], "helpers get it, too")

        # The service manager starts the installed program again.
        c.stop()
        c = Coordinator(bin_dir, tmp_path / "c", extra=ports)
        assert version() == NEW_VERSION

        # A version that does not start: the installed one is used again.
        broken = '#!/bin/sh\n[ "$1" = --version ] && echo corefarm-coordinator 9.9.10\nexit 1\n'
        assert send(all_systems_package(tmp_path / "broken.tar.gz", "9.9.10", broken))[0] == 200
        wait_for(lambda: not c.alive, "the broken version to stop")
        c = Coordinator(bin_dir, tmp_path / "c", extra=ports)
        assert version() == old
        assert "version 9.9.10 did not start" in c.text()
        assert not list((tmp_path / "c" / "upgrade").iterdir()), "nothing is left behind"

        # A version that is not the one in the file name is not started.
        status, answer = send(all_systems_package(tmp_path / "odd.tar.gz", "9.9.11", script))
        assert status == 400
        assert "can't be started" in answer["error"]
        assert version() == old
    finally:
        c.stop()


def test_note_about_a_new_release(bin_dir, tmp_path, monkeypatch):
    """The coordinator finds a release on GitHub, and upgrades to it from there."""
    site = tmp_path / "site"
    site.mkdir()
    real = binary(bin_dir, "corefarm-coordinator")
    script = f'#!/bin/sh\nCOREFARM_VERSION_OVERRIDE={NEW_VERSION} exec "{real}" "$@"\n'
    package = all_systems_package(site / f"corefarm-{NEW_VERSION}-all-systems.tar.gz", NEW_VERSION, script)
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=site)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as web:
        threading.Thread(target=web.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{web.server_port}"
        asset = {"name": package.name, "browser_download_url": f"{url}/{package.name}"}
        (site / "latest").write_text(json.dumps(
            {"tag_name": f"v{NEW_VERSION}", "html_url": f"{url}/notes", "assets": [asset]}))
        monkeypatch.setenv("COREFARM_RELEASE_URL", f"{url}/latest")

        (tmp_path / "off.toml").write_text("[coordinator]\nrelease_check = false\n")
        off = Coordinator(bin_dir, tmp_path / "off", extra=["--config", str(tmp_path / "off.toml")])
        ports = ["--listen", f"127.0.0.1:{free_port()}", "--ui", f"127.0.0.1:{free_port()}"]
        c = Coordinator(bin_dir, tmp_path / "c", extra=ports)

        def state():
            try:
                return c.state()
            except OSError:
                return {}  # it restarts

        try:
            release = wait_for(lambda: state().get("release"), "the release")
            assert release == {"version": NEW_VERSION, "url": asset["browser_download_url"], "notes": f"{url}/notes"}
            assert off.state()["release"] is None
            assert off.api("/api/release-check", {}) == (200, {"release": release}), "the button works anyway"
            assert off.state()["release"] == release
            assert c.api("/api/upgrade", {"url": release["url"]})[0] == 200
            wait_for(lambda: state().get("version") == NEW_VERSION, "the new version")
            assert state()["release"] is None, "nothing newer is left"
            assert c.api("/api/release-check", {}) == (200, {"release": None})
            (site / "latest").write_text("no JSON")
            assert c.api("/api/release-check", {})[0] == 502
        finally:
            c.stop()
            off.stop()
            web.shutdown()


def test_corefarm_upgrade_gets_the_package(farm, bin_dir, tmp_path):
    """Without a file, `corefarm upgrade` asks the coordinator, over TLS."""
    pki = tmp_path / "pki"
    subprocess.run([binary(bin_dir, "corefarm"), "certs", "init", str(pki)], check=True, capture_output=True)
    c = farm.coord(tls=pki)
    installed = tmp_path / "installed"
    installed.mkdir()
    shutil.copy2(binary(bin_dir, "corefarm"), installed)
    user_config = tmp_path / "home" / "corefarm" / "config.toml"
    user_config.parent.mkdir(parents=True)

    def upgrade():
        env = {"PATH": os.environ["PATH"], "HOME": str(tmp_path), "XDG_CONFIG_HOME": str(tmp_path / "home"),
               "COREFARM_SOCKET": str(tmp_path / "none.sock")}
        r = subprocess.run([installed / "corefarm", "upgrade"], env=env, capture_output=True, text=True, timeout=30)
        return r.returncode, r.stdout + r.stderr

    def offer(version):
        name = f"corefarm-{version}-{platform.machine()}-unknown-linux-musl"
        script = f'#!/bin/sh\n# $upgrade\necho "{version}: $*"\n'.encode()
        info = tarfile.TarInfo(f"{name}/setup.sh")
        info.size = len(script)
        downloads = farm.root / "coord" / "downloads"
        shutil.rmtree(downloads, ignore_errors=True)
        downloads.mkdir()
        with tarfile.open(downloads / f"{name}.tar.gz", "w:gz") as tar:
            tar.addfile(info, io.BytesIO(script))

    code, text = upgrade()
    assert (code, "no coordinator in the config file" in text) == (1, True), text

    # An initiator.
    user_config.write_text(f'[daemon]\ncoordinator = "{c.addr}"\ntls = "{pki}"\n')
    code, text = upgrade()
    assert (code, "has no package for" in text) == (1, True), text
    offer("0.0.1")
    code, text = upgrade()
    assert (code, "nothing newer" in text) == (0, True), text
    offer(NEW_VERSION)
    code, text = upgrade()
    assert (code, f"{NEW_VERSION}: --upgrade --prefix {installed}" in text) == (0, True), text

    # Only a helper: the config of its service is next to the program.
    user_config.unlink()
    (installed / "config.toml").write_text(f'[helper]\ncoordinator = "{c.addr}"\ntls = "{pki}"\n')
    code, text = upgrade()
    assert (code, f"{NEW_VERSION}: --upgrade" in text) == (0, True), text
    assert not c.api("/api/state")[1]["helpers"], "asking for a package registers nobody"
