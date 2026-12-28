"""Installs corefarm for real with the setup script of an unpacked archive.

    python tests/setup_test.py ARCHIVE_DIR

For throwaway machines (CI): it installs system services, checks them, runs
the setup again as an upgrade and uninstalls. Linux and Windows.
"""

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

WINDOWS = os.name == "nt"
# What to answer, by a part of the question; everything else gets the default.
ANSWERS = [("Jobs to run at once", "2"), ("Create a join code", "alice")]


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
    r = subprocess.run(argv, cwd=cwd, input=stdin, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                       timeout=180)
    return r.returncode, r.stdout


def expect(result, code=0):
    print(result[1], flush=True)
    assert (result[0] == 0) == (code == 0), f"exit code {result[0]}"
    return result[1]


def helpers():
    with urllib.request.urlopen("http://127.0.0.1:7680/api/state", timeout=5) as r:
        return json.load(r)["helpers"]


def check_farm():
    deadline = time.time() + 20
    while True:
        found = helpers()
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
        # Directory, coordinator, helper, address, slots, certificates, user, firewall.
        first = run(script, out, "\n\n\n\n2\n\nalice\nno\n")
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

    request = urllib.request.Request("http://127.0.0.1:7680/api/join-code", b"{}", {"X-Corefarm": "1"})
    with urllib.request.urlopen(request, timeout=10) as r:
        code = json.load(r)["code"]
    assert code.split("/")[0] == helper_code.split("/")[0], "the web UI must use the same address"
    expect(run(redeem + [code, "--role", "helper", "--out", "from-ui"], out))

    print("=== run again, as an upgrade")
    config = (data / "config.toml").read_text()
    expect(run(script + yes, out))
    check_farm()
    assert (data / "config.toml").read_text() == config

    print("=== uninstall")
    expect(run(script + uninstall, out))
    try:
        helpers()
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
