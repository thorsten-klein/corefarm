"""Farm management: build timeline, history, analytics, pools, fair share,
login, coordinator failover, autoscale hooks and the console build summary."""

import csv
import io
import os
import subprocess

import pytest

from conftest import IS_LINUX, NSRC, Coordinator, Daemon, app_output, binary, free_port, wait_for


@pytest.fixture
def needs_linux():
    if not IS_LINUX:
        pytest.skip("needs Linux (exec-mode routing of non-compilers, interception)")


def coord_with_helpers(farm, pools=("default", "default")):
    c = farm.coord()
    for i, pool in enumerate(pools):
        farm.helper(sandbox=False, slots=2, extra=["--coordinator", c.addr, "--name", f"h{i}", "--pool", pool])
    wait_for(lambda: len(c.state()["helpers"]) == len(pools) and all(h["online"] for h in c.state()["helpers"]),
             "helpers to register")
    return c


def finished_build(c, jobs=NSRC):
    st = wait_for(lambda: (s := c.state())["totals"]["jobs"] >= jobs and s, "job reports")
    return st["builds"][0]


def test_timeline_data_and_csv_export(farm, project, reference_output, needs_make):
    c = coord_with_helpers(farm)
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: farm.daemon.text().count("(from coordinator)") == 2, "daemon to learn helpers")
    farm.make(project)
    assert app_output(project) == reference_output
    b = finished_build(c)

    status, detail = c.api(f"/api/builds/{b['id']}")
    assert status == 200
    jobs = detail["jobs"]
    assert len(jobs) == NSRC
    for j in jobs:
        assert j['outcome'] == 'remote', j
        assert j['success'], j
        assert j["host"] in ("h0", "h1")
        assert j["lane"] in (0, 1), "two slots per helper"
        assert detail["build"]["started_ms"] <= j["started_ms"] <= detail["build"]["ended_ms"]
    assert detail["build"]["wall_ms"] == detail["build"]["ended_ms"] - detail["build"]["started_ms"]
    assert c.api("/api/builds/999999")[0] == 404

    status, headers, body = c.raw("/api/jobs.csv")
    assert status == 200
    assert headers['Content-Type'].startswith('text/csv')
    rows = list(csv.DictReader(io.StringIO(body.decode())))
    assert len(rows) == NSRC
    assert {r['outcome'] for r in rows} == {'remote'}
    status, _, body = c.raw("/api/builds.csv")
    rows = list(csv.DictReader(io.StringIO(body.decode())))
    assert rows[0]['id'] == str(b['id'])
    assert rows[0]['remote'] == str(NSRC)

    stats = c.api("/api/stats")[1]
    assert stats["totals"]["jobs"] == NSRC
    assert stats["initiators"][0]["remote"] == NSRC


def test_history_survives_a_coordinator_restart(farm, project, needs_make):
    c = coord_with_helpers(farm, pools=("default",))
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to learn the helper")
    farm.make(project)
    b = finished_build(c)
    assert c.api("/api/helpers/h0", {"slots": 1})[0] == 200
    c.stop()

    c2 = Coordinator(farm.bin_dir, farm.root / "coord")
    farm.coordinator = c2
    st = c2.state()
    assert st['builds']
    assert st['builds'][0]['id'] == b['id']
    assert st["builds"][0]["remote"] == NSRC
    assert c2.api(f"/api/builds/{b['id']}")[1]["jobs"][0]["host"] == "h0"
    audit = c2.api("/api/audit")[1]
    assert audit[0]['action'] == 'helper h0'
    assert 'slots' in audit[0]['detail']
    assert (farm.root / "coord" / "coordinator-jobs.jsonl").exists()


def test_pools_keep_helpers_apart(farm, project, reference_output, needs_make):
    c = coord_with_helpers(farm, pools=("gpu", "default"))
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to learn helpers")
    farm.make(project)
    assert app_output(project) == reference_output
    gpu = farm.helpers[0].addr
    remote = farm.daemon.lines("remote")
    assert len(remote) == NSRC, farm.logs()
    assert not [l for l in remote if gpu in l], farm.logs()

    # Moving the daemon to the gpu pool in the UI swaps its helpers.
    name = c.state()["initiators"][0]["name"]
    assert c.api(f"/api/initiators/{name}", {"pool": "gpu"})[0] == 200
    wait_for(lambda: f"{farm.helpers[1].addr}: no longer offered" in farm.daemon.text(), "daemon to switch pools")
    assert c.state()["initiators"][0]["pool"] == "gpu"


def start_sleepers(farm, daemon, n, secs):
    env = dict(os.environ, COREFARM_SOCKET=daemon.endpoint, COREFARM_EXEC="sleep")
    env.pop("LD_PRELOAD", None)
    return [subprocess.Popen([farm.wrapper(), "sleep", str(secs)], env=env) for _ in range(n)]


def test_fair_share_between_two_initiators(farm, needs_linux):
    # The helper can't run `sleep` (no sandbox), so the jobs run unmetered on
    # the initiators and count as demand for the pool's 4 slots.
    c = coord_with_helpers(farm, pools=("default",))
    assert c.api("/api/helpers/h0", {"slots": 4})[0] == 200
    wait_for(lambda: c.state()["totals"]["slots_offered"] == 4, "4 offered slots")
    daemons = []
    for user, prio in (("ann", "3"), ("bob", "1")):
        env = dict(os.environ, USER=user)
        d = Daemon(farm.bin_dir, farm.root, [], 0, coordinator=c.addr, extra=["--priority", prio], env=env,
                   log_name=f"corefarmd-{user}.log")
        daemons.append(d)
    try:
        jobs = [p for d in daemons for p in start_sleepers(farm, d, 4, 8)]

        def limits():
            st = {i["name"].split("@")[0]: i for i in c.state()["initiators"]}
            busy = all(st.get(u, {}).get("demand", {}).get("waiting") == 4 for u in ("ann", "bob"))
            return busy and (st["ann"]["max_remote"], st["bob"]["max_remote"])

        assert wait_for(limits, "both initiators to report demand") == (3, 1)
        for p in jobs:
            p.wait(timeout=30)
    finally:
        for d in daemons:
            d.stop()


@pytest.fixture
def users_file(farm, bin_dir):
    def hashed(pw):
        r = subprocess.run([binary(bin_dir, "corefarm-coordinator"), "hash-password"], input=pw + "\n",
                           capture_output=True, text=True, check=True)
        return r.stdout.strip()

    r = subprocess.run([binary(bin_dir, "corefarm-coordinator"), "gen-token", "ci", "admin"], capture_output=True,
                       text=True, check=True)
    token = r.stdout.split("it is not stored): ")[1].split()[0]
    snippet = r.stdout.split("add to the users file:")[1]
    path = farm.root / "users.toml"
    path.write_text(f'[[user]]\nname = "ann"\nrole = "admin"\npassword = "{hashed("adminpw")}"\n'
                    f'[[user]]\nname = "vic"\nrole = "viewer"\npassword = "{hashed("viewpw")}"\n{snippet}')
    return path, token


def login(c, user, pw):
    status, headers, _ = c.raw("/api/login", {"user": user, "password": pw})
    assert status == 200, status
    return headers["Set-Cookie"].split(";")[0]


def test_login_and_roles(farm, users_file):
    path, token = users_file
    c = farm.coord(extra=["--users", str(path)])
    assert c.api("/api/state")[0] == 401
    assert c.api("/api/settings", {"max_load": 1})[0] == 401
    assert c.raw("/api/login", {"user": "ann", "password": "wrong"})[0] == 401

    viewer = login(c, "vic", "viewpw")
    assert c.api("/api/state", headers={"Cookie": viewer})[0] == 200
    assert c.api("/api/settings", {"max_load": 1}, headers={"Cookie": viewer})[0] == 403

    admin = login(c, "ann", "adminpw")
    assert c.api("/api/settings", {"max_load": 1}, headers={"Cookie": admin})[0] == 200
    assert c.api("/api/me", headers={"Cookie": admin})[1] == {
        "user": "ann", "role": "admin", "login": True, "upgrade": True}

    bearer = {"Authorization": f"Bearer {token}"}
    assert c.api("/api/settings", {"max_load": 2}, header=False, headers=bearer)[0] == 200
    audit = c.api("/api/audit", headers=bearer)[1]
    assert [a["user"] for a in audit[:2]] == ["token:ci", "ann"]
    assert c.api("/api/state", headers={"Authorization": "Bearer nope"})[0] == 401

    # Everybody can change their own password; other sessions end.
    other = login(c, "vic", "viewpw")
    change = {"old": "viewpw", "new": "a new password"}
    assert c.api("/api/password", change | {"old": "wrong"}, headers={"Cookie": viewer})[0] == 403
    assert c.api("/api/password", change | {"new": "short"}, headers={"Cookie": viewer})[0] == 400
    assert c.api("/api/password", change, headers=bearer)[0] == 403
    assert c.api("/api/password", change, headers={"Cookie": viewer})[0] == 200
    assert c.api("/api/state", headers={"Cookie": viewer})[0] == 200
    assert c.api("/api/state", headers={"Cookie": other})[0] == 401
    login(c, "vic", "a new password")
    text = path.read_text()
    assert "a new password" not in text
    assert text.count("[[user]]") == 2


def test_failover_to_the_second_coordinator(farm, project, reference_output, needs_make):
    c1 = farm.coord()
    c2 = Coordinator(farm.bin_dir, farm.root / "coord2")
    try:
        both = f"{c1.addr},{c2.addr}"
        farm.helper(sandbox=False, extra=["--coordinator", both, "--name", "h"])
        wait_for(lambda: c1.state()["helpers"], "helper on the first coordinator")
        assert not c2.state()["helpers"]
        farm.start(static_helpers=False, extra=["--coordinator", c1.addr, "--coordinator", c2.addr])
        wait_for(lambda: c1.state()["initiators"], "daemon on the first coordinator")

        c1.stop()
        wait_for(lambda: [h for h in c2.state()["helpers"] if h["offered"]], "helper to fail over", timeout=30)
        wait_for(lambda: [i for i in c2.state()["initiators"] if i["online"]], "daemon to fail over", timeout=30)
        # The daemon may reach the standby before the helper does and get an
        # empty list first; wait until it has the helper from the standby.
        def has_helper_again():
            tail = farm.daemon.text().split("standby", 1)[-1]
            return tail.rfind("helper h (") >= tail.rfind("no longer offered")
        wait_for(has_helper_again, "daemon to get the helper from the standby", timeout=30)
        farm.make(project)
        assert app_output(project) == reference_output
        assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()
        assert "standby" in farm.daemon.text()
    finally:
        c2.stop()


def test_autoscale_hook_runs(farm, tmp_path, needs_linux):
    out = tmp_path / "scaled"
    cfg = tmp_path / "coord.toml"
    cfg.write_text("[coordinator]\n"
                   f"scale_up = \"echo $COREFARM_WANTED_SLOTS $COREFARM_POOL > '{out}'\"\n"
                   "scale_up_after_secs = 0\nscale_interval_secs = 1\n")
    c = farm.coord(extra=["--config", str(cfg)])
    d = farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: c.state()["initiators"], "daemon to register")
    jobs = start_sleepers(farm, d, 2, 12)
    try:
        wait_for(lambda: out.exists() and out.read_text().strip(), "scale_up to run", timeout=30)
        assert out.read_text().split() == ["2", "default"]
        wait_for(lambda: any(a["user"] == "autoscale" for a in c.api("/api/audit")[1]), "audit entry")
    finally:
        for p in jobs:
            p.kill()


def test_console_summary(farm, project, needs_linux, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    r = farm.make(project, intercept=True)
    assert "[corefarm] build finished in" in r.stderr, r.stderr
    assert f"{NSRC} jobs ({NSRC} remote, 0 local, 0 cached, 0 fallback), cache hits 0 %" in r.stderr, r.stderr

    subprocess.run(["make", "-s", "clean"], cwd=project, check=True)
    r = farm.make(project, intercept=True, COREFARM_SUMMARY="0")
    assert "build finished" not in r.stderr


def test_console_summary_counts_fallbacks(farm, project, needs_linux, needs_make):
    # No daemon: every job falls back, and the summary says why.
    farm.helper(sandbox=False)
    farm.start()
    farm.daemon.stop()
    r = farm.make(project, intercept=True)
    assert f"0 remote, 0 local, 0 cached, {NSRC} fallback" in r.stderr, r.stderr
    assert f"top fallback reasons: {NSRC}x corefarmd not reachable" in r.stderr


def test_join_codes(farm, bin_dir, tmp_path):
    """Machines get their certificates from the coordinator, with a code."""
    corefarm = binary(bin_dir, "corefarm")
    ca = tmp_path / "ca"

    def certs(*args, ok=True):
        r = subprocess.run([corefarm, "certs", *map(str, args)], capture_output=True, text=True)
        assert (r.returncode == 0) == ok, r.stdout + r.stderr
        return r.stdout.strip() if ok else r.stderr

    certs("init", ca)
    c = Coordinator(bin_dir, tmp_path / "coord", tls=ca)
    try:
        # The web UI makes codes for helpers, but not for foreign web pages.
        status, answer = c.api("/api/join-code", {})
        assert status == 200
        assert answer["code"].startswith(c.addr + "/")
        certs("join", answer["code"], "--role", "helper", "--out", tmp_path / "from-ui")
        assert not answer["initiator"]
        assert "for a helper" in certs("join", answer["code"], "--role", "initiator", "--out", tmp_path / "x", ok=False)
        # With the certificate from the setup, they are also for one initiator.
        certs("bundle", "--ca", ca, "--name", "web-ui", "--coordinator", c.addr, "-o", ca / "initiator")
        answer = c.api("/api/join-code", {})[1]
        assert answer["initiator"]
        certs("join", answer["code"], "--role", "helper", "--out", tmp_path / "ui-helper")
        certs("join", answer["code"], "--role", "initiator", "--out", tmp_path / "ui-initiator")
        assert c.addr in (tmp_path / "ui-initiator" / "config.toml").read_text()
        certs("join", answer["code"], "--role", "initiator", "--out", tmp_path / "x", ok=False)
        # A new machine is set up for both roles, but only starts with the chosen ones.
        answer = c.api("/api/join-code", {"helper": False})[1]
        new = dict(os.environ, HOSTNAME="new-box", USER="eve")
        subprocess.run([corefarm, "certs", "join", answer["code"], "--role", "initiator", "--out", tmp_path / "new"],
                       env=new, check=True)
        wait_for(lambda: "eve@new-box" in [i["name"] for i in c.state()["initiators"]], "the new initiator")
        assert all(i["settings"]["enabled"] for i in c.state()["initiators"])
        answer = c.api("/api/join-code", {"initiator": False})[1]
        subprocess.run([corefarm, "certs", "join", answer["code"], "--role", "initiator", "--out", tmp_path / "off"],
                       env=dict(new, HOSTNAME="off-box"), check=True)
        wait_for(lambda: [i["name"] for i in c.state()["initiators"] if not i["settings"]["enabled"]]
                 == ["eve@off-box"], "the initiator that is off")
        assert c.api("/api/initiators/eve@off-box", {"enabled": True})[0] == 200
        assert c.api("/api/initiators/eve@off-box/forget", {})[0] == 200
        assert "eve@off-box" not in [i["name"] for i in c.state()["initiators"]]
        assert c.api("/api/join-code", {"root": True})[0] == 400
        assert c.api("/api/join-code", {}, headers={"Host": "evil.example"})[0] == 403
        assert c.api("/api/join-code", {}, header=False)[0] == 403
        where = ["--ca", ca, "--coordinator", c.addr, "--join-dir", tmp_path / "coord" / "join"]
        code = certs("invite", "--helper-machine", *where)
        certs("join", code, "--role", "helper", "--out", tmp_path / "helper")
        assert (tmp_path / "helper" / "helper.key").stat().st_mode & 0o077 == 0
        farm.helper(sandbox=False, tls=tmp_path / "helper", extra=["--coordinator", c.addr, "--name", "joined"])
        wait_for(lambda: [h["name"] for h in c.state()["helpers"] if h["online"]] == ["joined"], "helper to register")

        # The address and the directory are remembered.
        code = certs("invite", "--name", "alice", "--initiator-only", "--ca", ca)
        assert "for an initiator" in certs("join", code, "--role", "helper", "--out", tmp_path / "x", ok=False)
        home = tmp_path / "home"
        env = {"PATH": os.environ["PATH"], "HOME": str(home), "XDG_CONFIG_HOME": str(home / ".config")}
        init = [corefarm, "init", "--join", code, "--yes", "--no-doctor"]
        r = subprocess.run(init, env=env, capture_output=True, text=True)
        assert r.returncode == 0, r.stderr
        config = home / ".config" / "corefarm"
        assert c.addr in (config / "config.toml").read_text()
        assert sorted(p.name for p in config.iterdir()) == ["config.toml", "tls"]
        wait_for(lambda: not list((tmp_path / "coord" / "join").glob("*.taken")), "the code to be used up")
        r = subprocess.run([*init, "--force"], env=env, capture_output=True, text=True)
        assert r.returncode != 0
        assert "unknown, used or expired" in r.stderr
        assert "alice joined" in c.text()
        assert any(e["action"] == "join" for e in c.api("/api/audit")[1])
    finally:
        c.stop()


def test_helpers_that_cannot_be_reached_get_a_warning(farm):
    c = farm.coord()
    blocked = f"127.0.0.1:{free_port()}"
    farm.helper(sandbox=False, extra=["--coordinator", c.addr, "--name", "good"])
    farm.helper(sandbox=False, extra=["--coordinator", c.addr, "--name", "blocked", "--advertise", blocked])

    def helpers():
        return {h["name"]: h for h in c.state()["helpers"]}

    wait_for(lambda: helpers().get("blocked", {}).get("unreachable"), "the warning")
    assert helpers()["blocked"]["online"]
    assert helpers()["good"]["unreachable"] is None
    assert f"helper blocked is not reachable at {blocked}" in c.text()
    # A check is only a connection that is closed again; helpers don't log it.
    assert "connection:" not in farm.helpers[0].text()


def test_roles_limits_and_charts_of_a_machine(farm, project, reference_output, needs_make):
    c = coord_with_helpers(farm)
    farm.start(static_helpers=False, coordinator=c.addr)
    wait_for(lambda: "(from coordinator)" in farm.daemon.text(), "daemon to learn helpers")
    name = c.state()["initiators"][0]["name"]
    path = f"/api/initiators/{name}"

    def initiator():
        return c.state()["initiators"][0]

    # A limit of its own.
    assert c.api(path, {"max_remote": 0})[0] == 400
    assert c.api(path, {"max_remote": 1})[0] == 200
    assert initiator()["max_remote"] == 1
    assert c.api("/api/helpers/h0", {"max_load": -1})[0] == 400
    assert c.api("/api/helpers/h0", {"min_free_mem_mb": 2**40})[0] == 200
    if c.state()["helpers"][0]["free_mem_mb"] is not None:
        assert c.state()["helpers"][0]["status"].startswith("low memory")
        assert c.state()["helpers"][1]["status"] == "available"

    # Not an initiator any more: it gets no helpers and builds alone.
    assert c.api(path, {"enabled": False, "max_remote": None})[0] == 200
    wait_for(lambda: f"{farm.helpers[1].addr}: no longer offered" in farm.daemon.text(), "daemon to lose its helpers")
    farm.make(project)
    assert app_output(project) == reference_output
    assert not farm.daemon.lines("remote"), farm.logs()
    env = dict(os.environ, COREFARM_SOCKET=farm.daemon.endpoint)
    r = subprocess.run([binary(farm.bin_dir, "corefarm"), "doctor"], env=env, capture_output=True, text=True)
    assert "this initiator is switched off" in r.stdout, r.stdout
    assert "every job runs locally" not in r.stdout

    # The charts get a point every 10 seconds.
    samples = wait_for(lambda: c.api("/api/helpers/h1/history")[1], "the first point", timeout=20)
    assert samples[0]["slots"] > 0
    assert samples[0]["load"] is not None
    assert c.api(f"{path}/history")[1][0]["waiting"] is not None
    assert c.api("/api/helpers/nobody/history") == (200, [])
