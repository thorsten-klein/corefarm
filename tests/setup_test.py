"""Installs corefarm for real with the setup script of an unpacked archive.

    python tests/setup_test.py ARCHIVE_DIR

For throwaway machines (CI): it installs system services, checks them, runs
the setup again as an upgrade and uninstalls. Linux and Windows.
"""

import contextlib
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request

WINDOWS = os.name == "nt"
# What to answer, by a part of the question; everything else gets the default.
PASSWORD = "open sesame 1"
ANSWERS = [("assword", PASSWORD), ("Jobs to run at once", "2"), ("Create a join code", "alice")]


def interactive_unix(argv, cwd):
    """Runs argv on a terminal and answers its questions."""
    import pty

    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(cwd)
        os.execvp(argv[0], argv)
    out = pending = b""
    while True:
        try:
            data = os.read(fd, 4096)
        except OSError:  # Linux reports the end this way
            break
        if not data:
            break
        out += data
        pending += data
        if pending.endswith(b": "):
            question = pending.decode().splitlines()[-1]
            os.write(fd, (next((a for q, a in ANSWERS if q in question), "") + "\n").encode())
            pending = b""
    return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]), out.decode()


def run(argv, cwd, stdin=""):
    p = subprocess.Popen(argv, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                         text=True)
    lines = []
    reader = threading.Thread(target=lambda: lines.extend(iter(p.stdout.readline, "")), daemon=True)
    reader.start()
    with contextlib.suppress(OSError):  # it may end without reading
        p.stdin.write(stdin)
        p.stdin.close()
    try:
        code = p.wait(timeout=180)
    except subprocess.TimeoutExpired:
        p.kill()
        raise AssertionError(f"{argv} takes too long:\n{''.join(lines)}") from None
    reader.join(timeout=20)
    assert not reader.is_alive(), f"something started by {argv} keeps the output open:\n{''.join(lines)}"
    return code, "".join(lines)


def expect(result, code=0):
    print(result[1], flush=True)
    assert (result[0] == 0) == (code == 0), f"exit code {result[0]}"
    return result[1]


def api(path, body=None, cookie=""):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request("http://127.0.0.1:7680" + path, data, {"X-Corefarm": "1", "Cookie": cookie})
    with urllib.request.urlopen(request, timeout=10) as r:
        return json.load(r), (r.headers["Set-Cookie"] or "").split(";")[0]


def login(password=PASSWORD):
    return api("/api/login", {"user": "admin", "password": password})[1]


def helpers(cookie):
    return api("/api/state", cookie=cookie)[0]["helpers"]


def check_farm(password=PASSWORD):
    cookie = login(password)
    deadline = time.time() + 20
    while True:
        found = helpers(cookie)
        if [h["status"] for h in found if h["online"]] == ["available"] or time.time() > deadline:
            break
        time.sleep(1)
    print(found, flush=True)
    (h,) = [h for h in found if h["online"]]
    assert h["status"] == "available"
    assert h["slots"] == 2
    assert not h["addr"].startswith("127."), "other machines can't reach this address"


def main():
    archive = pathlib.Path(sys.argv[1]).resolve()
    out = pathlib.Path(tempfile.mkdtemp(prefix="setup test "))  # with a space, on purpose
    if WINDOWS:
        script = ["cmd", "/c", str(archive / "setup.cmd")]
        yes, uninstall, no_coordinator = ["-Yes"], ["-Uninstall"], ["-NoCoordinator", "-Helper"]
        join, tls = "-Join", "-Tls"
        # Directory, coordinator, helper, address, password (twice), slots, certificates, user, firewall.
        first = run(script, out, f"\n\n\n\n{PASSWORD}\n{PASSWORD}\n2\n\nalice\nno\n")
        installed = pathlib.Path(os.environ["ProgramFiles"]) / "corefarm"
        data = pathlib.Path(os.environ["ProgramData"]) / "corefarm"
    else:
        script = ["sh", str(archive / "setup.sh")]
        yes, uninstall, no_coordinator = ["--yes"], ["--uninstall"], ["--no-coordinator", "--helper"]
        join, tls = "--join", "--tls"
        first = interactive_unix(script, out)
        installed = data = pathlib.Path("/opt/corefarm")

    print("=== first install")
    text = expect(first)
    check_farm()
    helper_code, user_code = re.findall(r"\S+:7690/[0-9a-f]{32}-[0-9a-f]{32}", text)
    assert not list(out.iterdir()), "no files are left behind"
    if WINDOWS:
        acl = subprocess.run(["icacls", str(installed / "ca")], capture_output=True, text=True).stdout
        print(acl)
        assert "LOCAL SERVICE" not in acl
        assert "Users" not in acl
    else:
        assert not os.access(installed / "ca" / "ca.key", os.R_OK)
        assert not os.access(data / "tls" / "helper.key", os.R_OK)

    if not WINDOWS:
        print("=== the user who ran the setup is an initiator")
        assert "use the farm" in text
        found = api("/api/state", cookie=login())[0]["initiators"]
        assert [i["name"].split("@")[0] for i in found if i["online"]] == [os.environ.get("USER") or os.getlogin()]

    print("=== join codes")
    corefarm = str(installed / ("corefarm.exe" if WINDOWS else "corefarm"))
    redeem = [corefarm, "certs", "join"]
    expect(run(redeem + [helper_code, "--role", "helper", "--out", "tls"], out))
    assert (out / "tls" / "helper.key").is_file()
    expect(run(redeem + [user_code, "--role", "initiator", "--out", "alice"], out))
    assert "7690" in (out / "alice" / "config.toml").read_text()
    expect(run(redeem + [user_code, "--role", "initiator", "--out", "again"], out), code=1)
    # The service must not have needed or seen the CA key; new codes work later, too.
    admin = [] if WINDOWS else ["sudo"]
    code = expect(run(admin + [corefarm, "certs", "invite", "--helper-machine"], out)).strip()
    expect(run(redeem + [code, "--role", "helper", "--out", "later"], out))

    address = helper_code.split("/")[0]
    cookie = login()
    guide = api("/api/join-code", {}, cookie)[0]
    code = guide["code"]
    assert code.split("/")[0] == helper_code.split("/")[0], "the web UI must use the same address"
    expect(run(redeem + [code, "--role", "helper", "--out", "from-ui"], out))

    print("=== the archive for other machines")
    machine = {"AMD64": "x86_64-pc-windows", "x86_64": "x86_64-unknown-linux"}.get(platform.machine(), "aarch64")
    (download,) = [d for target, d in guide["downloads"].items() if target.startswith(machine)]
    bundle = (archive / "packages").is_dir()
    assert len(guide["downloads"]) == (3 if bundle else 1)
    with urllib.request.urlopen(f"{guide['ui']}/download/{download['file']}", timeout=20) as r:  # no login
        content = r.read()
    assert hashlib.sha256(content).hexdigest() == download["sha256"]
    (out / download["file"]).write_bytes(content)
    shutil.unpack_archive(out / download["file"], out)
    unpacked = out / re.sub(r"\.(zip|tar\.gz)$", "", download["file"])
    if bundle:
        with urllib.request.urlopen("http://127.0.0.1:7680/docs/", timeout=10) as r:  # no login
            assert r.url.startswith("http://127.0.0.1"), "not the public documentation"
            assert b"corefarm" in r.read()
    names = {p.name for p in unpacked.iterdir()}
    assert script[-1].endswith(tuple(names)), "the setup script is in it"
    assert bundle or names == {p.name for p in archive.iterdir()}

    print("=== the commands of the web UI")

    def install(*args):
        if WINDOWS:
            command = f"irm {guide['ui']}/install.ps1 | iex; corefarm-join {' '.join(args)}"
            return run(["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command], out)
        with urllib.request.urlopen(f"{guide['ui']}/install.sh", timeout=10) as r:  # no login
            return run(["sh", "-s", *args], out, r.read().decode())

    expect(install("helper", code))
    check_farm()
    expect(install("initiator", "CODE"), code=1)
    assert guide["initiator"], "no command on the coordinator's machine is needed"
    if not WINDOWS:
        text = expect(install(code))
        assert "is registered" in text, "it is a helper"
        assert "exists and is kept" in text, "and was an initiator before"
        shutil.rmtree(pathlib.Path.home() / ".config" / "corefarm")
    text = expect(install(code))
    assert "is registered" in text, "it is a helper"
    (settings,) = re.findall(r"^wrote (.*config\.toml)$", text, re.MULTILINE)
    assert address in pathlib.Path(settings).read_text(), "and an initiator"
    expect(run(redeem + [code, "--role", "initiator", "--out", "twice"], out), code=1)

    print("=== password")
    join_password = redeem + [address, "--password-file", "-", "--out"]
    expect(run(join_password + ["by-password"], out, PASSWORD + "\n"))
    assert (out / "by-password" / "helper.key").is_file()
    expect(run(join_password + ["wrong"], out, "something else\n"), code=1)
    new_password = PASSWORD + " new"
    api("/api/password", {"old": PASSWORD, "new": new_password}, cookie)
    expect(run(join_password + ["old"], out, PASSWORD + "\n"), code=1)
    host = address.split(":")[0]
    with urllib.request.urlopen(f"http://{host}:7680/login", timeout=10) as r:
        assert r.status == 200, "the web UI must be open to the network"
    assert PASSWORD not in (data / "config.toml").read_text()

    print("=== run again, as an upgrade")
    config = (data / "config.toml").read_text()
    expect(run(script + yes, out))
    check_farm(new_password)
    assert (data / "config.toml").read_text() == config

    print("=== version")
    version = (installed / "VERSION").read_text().strip().removeprefix("v")
    for program in ("corefarm", "corefarmd", "corefarm-helper", "corefarm-coordinator"):
        assert expect(run([str(installed / program), "--version"], out)).split() == [program, version]
    assert api("/api/state", cookie=login(new_password))[0]["version"] == version

    print("=== corefarm upgrade")
    # The same package again, as another version.
    new = out / "corefarm-9.9.9-all-systems.tar.gz"
    (out / "VERSION").write_text("9.9.9\n")
    with tarfile.open(new, "w:gz") as tar:
        tar.add(archive, "corefarm-9.9.9", filter=lambda f: None if f.name == "corefarm-9.9.9/VERSION" else f)
        tar.add(out / "VERSION", "corefarm-9.9.9/VERSION")
    old_version = (installed / "VERSION").read_text().strip()
    text = expect(run([corefarm, "upgrade", str(new)], out))
    assert f"{old_version} -> 9.9.9" in text
    assert "stopped the old corefarmd" in text
    assert (installed / "VERSION").read_text().strip() == "9.9.9"
    check_farm(new_password)
    assert (data / "config.toml").read_text() == config
    downloads = api("/api/join-code", {}, login(new_password))[0]["downloads"]
    assert len(downloads) == (3 if bundle else 1)
    if WINDOWS:
        offered = os.listdir(data / "downloads")
    else:
        offered = expect(run(["sudo", "ls", "/opt/corefarm/state/downloads"], out)).split()
    assert sorted(offered) == sorted(d["file"] for d in downloads.values())

    print("=== corefarm upgrade, only programs")
    only = out / "only programs"
    only.mkdir()
    names = [pathlib.Path(corefarm).name, pathlib.Path(corefarm).name.replace("corefarm", "corefarmd")]
    for name in names:
        shutil.copy(installed / name, only)
    text = expect(run([str(only / names[0]), "upgrade", str(new)], out))
    assert (only / "VERSION").read_text().strip() == "9.9.9"
    assert {p.name for p in only.iterdir() if p.suffix != ".old"} == {*names, "VERSION"}
    expect(run([str(only / names[0]), "--version"], out))
    expect(run([corefarm, "upgrade", str(out / "VERSION")], out), code=1)

    print("=== reset the password")
    (out / "password.txt").write_text(PASSWORD + "\n")
    password_file = "-PasswordFile" if WINDOWS else "--password-file"
    expect(run(script + yes + [password_file, "password.txt"], out))
    check_farm()
    assert (data / "config.toml").read_text() == config

    print("=== uninstall")
    expect(run(script + uninstall, out))
    try:
        login()
    except OSError:
        pass
    else:
        raise AssertionError("the coordinator still runs")

    print("=== a helper that can't reach its coordinator is an error")
    for d in {installed, data}:
        if WINDOWS:
            shutil.rmtree(d)
        else:
            subprocess.run(["sudo", "rm", "-r", str(d)], check=True)
    text = expect(run(script + yes + no_coordinator + [join, "127.0.0.1:9", tls, "tls"], out), code=1)
    assert "can't reach its coordinator" in text
    expect(run(script + uninstall, out))
    print("setup works")


if __name__ == "__main__":
    main()
