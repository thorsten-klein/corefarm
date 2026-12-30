"""First-run experience: corefarm doctor, corefarm init, auto-starting corefarmd, build labels.

Every test uses a fake HOME and XDG directories, so nothing touches the real
user's config or state.
"""

import json
import os
import pathlib
import subprocess
import tempfile

import pytest

from conftest import IS_LINUX, NSRC, binary, wait_for


@pytest.fixture
def needs_linux():
    if not IS_LINUX:
        pytest.skip("needs Linux (interception)")


def fake_home(tmp_path: pathlib.Path) -> dict:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    env = dict(os.environ)
    for k in ("COREFARM_CONFIG", "LD_PRELOAD", "COREFARM_CACHE", "COREFARM_CACHE_REMOTE"):
        env.pop(k, None)
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"), XDG_STATE_HOME=str(home / ".state"),
               XDG_CACHE_HOME=str(home / ".cache"), COREFARM_AUTOSTART="0")
    return env


def short_socket() -> str:
    return str(pathlib.Path(tempfile.mkdtemp(prefix="cf-", dir="/tmp")) / "d.sock")


def corefarm(bin_dir, args, env, cwd=None):
    return subprocess.run([binary(bin_dir, "corefarm"), *args], env=env, cwd=cwd, capture_output=True, text=True,
                          stdin=subprocess.DEVNULL, timeout=120)


def doctor_json(bin_dir, env, *args, cwd=None):
    r = corefarm(bin_dir, ["doctor", "--json", *args], env, cwd=cwd)
    return r.returncode, json.loads(r.stdout)


def find(report, prefix):
    return [c for c in report["checks"] if c["title"].startswith(prefix)]


def kill_daemon(bin_dir, env):
    """Stops a daemon started in the background, by the pid doctor reports."""
    r = corefarm(bin_dir, ["doctor", "--json", "--no-start"], env)
    for c in json.loads(r.stdout)["checks"]:
        if c["title"].startswith("running: pid "):
            os.kill(int(c["title"].split()[2].rstrip(",")), 15)


# --------------------------------------------------------------------------
# doctor
# --------------------------------------------------------------------------

def test_doctor_reports_missing_daemon_with_fix(bin_dir, tmp_path):
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=str(tmp_path / "missing.sock"))
    r = corefarm(bin_dir, ["doctor"], env)
    assert r.returncode == 1, r.stdout
    assert "corefarmd is not running" in r.stdout
    assert "fix:" in r.stdout


def test_doctor_json_without_daemon(bin_dir, tmp_path):
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=str(tmp_path / "missing.sock"))
    code, report = doctor_json(bin_dir, env)
    assert code == 1
    assert report["ok"] is False
    daemon = find(report, "corefarmd is not running")
    assert daemon
    assert daemon[0]["level"] == "fail"
    assert daemon[0]["fix"]


def test_doctor_with_helper_is_ok(farm, bin_dir, tmp_path):
    h = farm.helper(sandbox=False)
    farm.start()
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=farm.daemon.endpoint)
    code, report = doctor_json(bin_dir, env)
    assert code == 0, json.dumps(report, indent=1)
    helper = find(report, f"helper {h.addr}")
    assert helper
    assert helper[0]["level"] == "ok"
    assert find(report, "running: pid ")


def test_doctor_text_marks_helper(farm, bin_dir, tmp_path):
    h = farm.helper(sandbox=False)
    farm.start()
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=farm.daemon.endpoint)
    r = corefarm(bin_dir, ["doctor"], env)
    assert r.returncode == 0, r.stdout
    assert f"✓ helper {h.addr}" in r.stdout


def test_doctor_without_helpers_says_how_to_add_them(farm, bin_dir, tmp_path):
    farm.start()
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=farm.daemon.endpoint)
    code, report = doctor_json(bin_dir, env)
    assert code == 1
    check = find(report, "no helpers and no coordinator")
    assert check
    assert any("helpers = " in f for f in check[0]["fix"])


def test_doctor_command_reports_unexported_files(farm, bin_dir, tmp_path, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    proj = tmp_path / "proj"
    (proj / ".git").mkdir(parents=True)
    # Two repositories side by side would form one workspace: keep proj alone.
    (proj / ".corefarm-root").write_text("")
    sdk = tmp_path / "sdk"
    (sdk / "include").mkdir(parents=True)
    (sdk / ".git").mkdir()  # a sibling repository: suggested as a whole
    (sdk / "include" / "sdk.h").write_text("#define SDK 1\n")
    (proj / "main.c").write_text('#include "sdk.h"\nint main(void) { return SDK - 1; }\n')
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=farm.daemon.endpoint)
    cmd = ["gcc", "-I", str(sdk / "include"), "-c", "main.c", "-o", "main.o"]
    code, report = doctor_json(bin_dir, env, "--", *cmd, cwd=proj)
    check = find(report, "1 files it reads are not exported")
    assert check, json.dumps(report, indent=1)
    assert str(sdk / "include" / "sdk.h") in check[0]["detail"]
    assert f'  exports = ["{sdk}"]' in check[0]["fix"]
    assert find(report, "gcc main.c: recognized")
    assert not (proj / "main.o").exists()


def test_doctor_traces_a_build(farm, bin_dir, project, tmp_path, needs_linux, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=farm.daemon.endpoint)
    code, report = doctor_json(bin_dir, env, "--jobs", "1", "--", "make", "-s", "-j1", cwd=project)
    assert find(report, "traced `make -s -j1`"), json.dumps(report, indent=1)
    assert [c for c in report["checks"] if "recognized, would run on a helper" in c["title"]]
    assert not farm.daemon.lines("remote"), "trace mode must not send jobs to helpers"


# --------------------------------------------------------------------------
# init
# --------------------------------------------------------------------------

def init_env(tmp_path):
    return dict(fake_home(tmp_path), COREFARM_SOCKET=str(tmp_path / "missing.sock"))


def test_init_writes_config(bin_dir, tmp_path):
    env = init_env(tmp_path)
    r = corefarm(bin_dir, ["init", "--helper", "box1:7700=8", "--cache", "--yes", "--no-doctor"], env)
    assert r.returncode == 0, r.stderr
    text = (tmp_path / "home" / ".config" / "corefarm" / "config.toml").read_text()
    assert 'helpers = ["box1:7700=8"]' in text
    assert "enabled = true" in text


def test_init_refuses_to_overwrite(bin_dir, tmp_path):
    env = init_env(tmp_path)
    cfg = tmp_path / "home" / ".config" / "corefarm" / "config.toml"
    corefarm(bin_dir, ["init", "--helper", "box1:7700", "--yes", "--no-doctor"], env)
    before = cfg.read_text()
    r = corefarm(bin_dir, ["init", "--helper", "box2:7700", "--yes", "--no-doctor"], env)
    assert r.returncode == 1
    assert "refusing to overwrite" in r.stderr
    assert '+ helpers = ["box2:7700"]' in r.stderr
    assert cfg.read_text() == before


def test_init_force_replaces_and_keeps_backup(bin_dir, tmp_path):
    env = init_env(tmp_path)
    cfg = tmp_path / "home" / ".config" / "corefarm" / "config.toml"
    corefarm(bin_dir, ["init", "--helper", "box1:7700", "--yes", "--no-doctor"], env)
    r = corefarm(bin_dir, ["init", "--helper", "box2:7700", "--force", "--yes", "--no-doctor"], env)
    assert r.returncode == 0, r.stderr
    assert "box2:7700" in cfg.read_text()
    assert "box1:7700" in cfg.with_suffix(".toml.bak").read_text()


def test_init_joins_a_bundle(bin_dir, tmp_path):
    bundle = tmp_path / "bundle"
    subprocess.run([binary(bin_dir, "corefarm"), "certs", "init", str(bundle)], check=True, capture_output=True)
    (bundle / "config.toml").write_text('[daemon]\ncoordinator = "farm.example:7690"\n')
    env = init_env(tmp_path)
    r = corefarm(bin_dir, ["init", "--join", str(bundle), "--yes", "--no-doctor"], env)
    assert r.returncode == 0, r.stderr
    conf = tmp_path / "home" / ".config" / "corefarm"
    text = (conf / "config.toml").read_text()
    assert 'coordinator = "farm.example:7690"' in text
    assert f'tls = "{conf / "tls"}"' in text
    assert (conf / "tls" / "initiator.key").is_file()
    assert not (conf / "tls" / "ca.key").exists()


# --------------------------------------------------------------------------
# auto-start
# --------------------------------------------------------------------------

def autostart_env(tmp_path, helper_addr, **extra):
    cfg = tmp_path / "farm.toml"
    cfg.write_text(f'[daemon]\nlocal_slots = 0\nhelpers = ["{helper_addr}=4"]\n')
    env = dict(fake_home(tmp_path), COREFARM_SOCKET=short_socket(), COREFARM_CONFIG=str(cfg))
    env.update(extra)
    return env


def test_run_starts_the_daemon(farm, bin_dir, project, tmp_path, needs_linux, needs_make):
    h = farm.helper(sandbox=False)
    env = autostart_env(tmp_path, h.addr, COREFARM_AUTOSTART="1")
    try:
        r = corefarm(bin_dir, ["run", "--", "make", "-s", "-j8"], env, cwd=project)
        assert r.returncode == 0, r.stderr
        assert "started corefarmd in the background" in r.stderr
        assert f"{NSRC} remote" in r.stderr, r.stderr
        log = tmp_path / "home" / ".state" / "corefarm" / "corefarmd.log"
        assert "listening on" in log.read_text()
    finally:
        kill_daemon(bin_dir, env)


def test_additional_config_files(farm, bin_dir, project, tmp_path, needs_linux, needs_make):
    """A project brings its own settings. The user's file has the helpers."""
    h = farm.helper(sandbox=False)
    (project / "corefarm.toml").write_text('[daemon]\nlocal_slots = 9\nhelpers = ["127.0.0.1:1=1"]\n')
    env = autostart_env(tmp_path, h.addr, COREFARM_AUTOSTART="1", COREFARM_CONFIGS="corefarm.toml")
    try:
        r = corefarm(bin_dir, ["run", "--", "make", "-s", "-j8"], env, cwd=project)
        assert r.returncode == 0, r.stderr
        assert f"{NSRC} remote" in r.stderr, r.stderr
        log = (tmp_path / "home" / ".state" / "corefarm" / "corefarmd.log").read_text()
        assert f"local slots: 0, helpers: {h.addr}=4, 127.0.0.1:1=1" in log
        r = corefarm(bin_dir, ["doctor"], env, cwd=project)
        assert "additional config file corefarm.toml" in r.stdout
        r = corefarm(bin_dir, ["doctor"], dict(env, COREFARM_CONFIGS="nope.toml"), cwd=project)
        assert r.returncode != 0
        assert "additional config file nope.toml is missing or invalid" in r.stdout
    finally:
        kill_daemon(bin_dir, env)


def test_autostart_off_runs_locally_and_says_why(farm, bin_dir, project, tmp_path, needs_linux, needs_make):
    h = farm.helper(sandbox=False)
    env = autostart_env(tmp_path, h.addr, COREFARM_AUTOSTART="0")
    r = corefarm(bin_dir, ["run", "--", "make", "-s", "-j8"], env, cwd=project)
    assert r.returncode == 0, r.stderr
    assert "auto-start is off" in r.stderr
    assert not os.path.exists(env["COREFARM_SOCKET"])
    assert not (tmp_path / "home" / ".state" / "corefarm" / "corefarmd.log").exists()


# --------------------------------------------------------------------------
# build labels
# --------------------------------------------------------------------------

def test_builds_carry_project_and_command(farm, project, needs_linux, needs_make):
    c = farm.coord()
    farm.helper(sandbox=False, extra=["--coordinator", c.addr])
    wait_for(lambda: sum(x["offered"] for x in c.state()["helpers"]) == 1, "helper to register")
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to learn the helper")
    farm.make(project, intercept=True)
    st = wait_for(lambda: (s := c.state())["totals"]["jobs"] >= NSRC and s, "job reports")
    build = st["builds"][0]
    assert build["project"] == "proj"
    assert build["cwd"] == str(project)
    assert build["command"] == "make -s -j8"
    assert build["label"] == "proj: make -s -j8"
    export = c.api("/api/builds.json")[1]
    assert export["builds"][0]["build"]["command"] == "make -s -j8"
