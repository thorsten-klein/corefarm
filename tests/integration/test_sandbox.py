"""Exec-mode sandbox: network isolation and block-wise transfer of large files.
Linux only (user namespaces, FUSE, overlayfs)."""

import hashlib
import os
import re
import socket
import threading
import zlib

import pytest

from conftest import wait_for

SYSTEM_PATH = "/usr/local/bin:/usr/bin:/bin"
MIB = 1 << 20


def run_sh(farm, project, script, check=True, **env):
    return farm.run([farm.wrapper(), "sh", "-c", script], cwd=project, check=check, COREFARM_EXEC="sh",
                    PATH=SYSTEM_PATH, **env)


def served(farm) -> int:
    return farm.daemon.served_kib() * 1024


def helper_jobs(helper, n) -> list:
    """The helper's log lines of its first `n` finished exec jobs. The helper
    logs a job after sending its result, so this waits for them."""
    pattern = r"\] \S+ exec .*"
    wait_for(lambda: len(re.findall(pattern, helper.text())) >= n, f"{n} exec jobs in the helper log")
    return re.findall(pattern, helper.text())[:n]


def fetched_mib(line) -> float:
    return float(re.search(r"fetched ([\d.]+) MiB", line).group(1))


# --------------------------------------------------------------------------
# Network isolation
# --------------------------------------------------------------------------

class Listener:
    """A TCP server on the host's loopback that counts connections."""

    def __init__(self):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.accepted = 0
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while True:
            try:
                c, _ = self.sock.accept()
            except OSError:
                return
            self.accepted += 1
            c.close()

    def close(self):
        self.sock.close()


@pytest.fixture
def listener():
    lst = Listener()
    yield lst
    lst.close()


# Tries the host's listener, then a listener of its own on 127.0.0.1. Exit 0
# when the outside is unreachable and loopback works.
PROBE = r"""
import socket, sys
outside = socket.socket()
outside.settimeout(5)
try:
    outside.connect(("127.0.0.1", int(sys.argv[1])))
    reached = True
except OSError:
    reached = False
srv = socket.socket(); srv.bind(("127.0.0.1", 0)); srv.listen(1)
cli = socket.create_connection(srv.getsockname(), timeout=5)
conn, _ = srv.accept(); cli.sendall(b"ping"); assert conn.recv(4) == b"ping"
print("outside reachable" if reached else "outside unreachable")
print("loopback ok")
"""


def probe(farm, project, port, **env):
    (project / "probe.py").write_text(PROBE)
    return farm.run([farm.wrapper(), "python3", "-I", "-S", "probe.py", str(port)], cwd=project, **python_env(**env))


def python_env(**env):
    # A POSIX TZ string keeps the C library away from /etc/localtime, which
    # is not exported.
    return dict(COREFARM_EXEC="python3", PATH=SYSTEM_PATH, TZ="UTC0", **env)


@pytest.fixture
def needs_python():
    if not os.path.exists("/usr/bin/python3"):
        pytest.skip("needs /usr/bin/python3")


def test_network_is_isolated_by_default(farm, home_project, listener, needs_sandbox, needs_python):
    farm.helper()
    farm.start()
    r = probe(farm, home_project, listener.port)
    assert r.stdout.splitlines() == ["outside unreachable", "loopback ok"], farm.logs()
    assert listener.accepted == 0
    assert len(farm.daemon.jobs("exec")) == 1, farm.logs()
    assert "network=isolated" in helper_jobs(farm.helpers[0], 1)[0]


def test_network_needs_helper_and_initiator(farm, home_project, listener, needs_sandbox, needs_python):
    farm.helper(extra=["--allow-network"])
    farm.start()
    # The helper allows it, but this job doesn't ask: still isolated.
    r = probe(farm, home_project, listener.port)
    assert r.stdout.splitlines()[0] == "outside unreachable", farm.logs()
    # Asked for per job: granted.
    r = probe(farm, home_project, listener.port, COREFARM_ALLOW_NETWORK="1")
    assert r.stdout.splitlines() == ["outside reachable", "loopback ok"], farm.logs()
    assert listener.accepted == 1
    assert len(farm.daemon.jobs("exec")) == 2, farm.logs()


def test_daemon_allow_network_is_denied_by_helper(farm, home_project, listener, needs_sandbox, needs_python):
    farm.helper()
    farm.start(extra=["--allow-network"])
    r = probe(farm, home_project, listener.port)
    assert r.stdout.splitlines()[0] == "outside unreachable", farm.logs()
    assert listener.accepted == 0
    assert len(farm.daemon.jobs("exec")) == 1, farm.logs()


def test_daemon_allow_network_with_permissive_helper(farm, home_project, listener, needs_sandbox, needs_python):
    farm.helper(extra=["--allow-network"])
    farm.start(extra=["--allow-network"])
    r = probe(farm, home_project, listener.port)
    assert r.stdout.splitlines()[0] == "outside reachable", farm.logs()
    assert listener.accepted == 1
    assert len(farm.daemon.jobs("exec")) == 1, farm.logs()


# --------------------------------------------------------------------------
# Block-wise transfer
# --------------------------------------------------------------------------

def write_random(path, size):
    with open(path, "wb") as f:
        remaining = size
        while remaining:
            n = min(remaining, 4 * MIB)
            f.write(os.urandom(n))
            remaining -= n


@pytest.fixture
def big_farm(farm, needs_sandbox):
    farm.helper()
    farm.start()
    return farm


def test_partial_read_of_large_file_fetches_little(big_farm, home_project):
    write_random(home_project / "big.bin", 50 * MIB)
    # Warm up: ships sh, dd and their libraries.
    run_sh(big_farm, home_project, "dd if=Makefile of=/dev/null 2>/dev/null")
    before = served(big_farm)
    offset_kib = 30 * 1024
    r = run_sh(big_farm, home_project, f"dd if=big.bin bs=1024 skip={offset_kib} count=1 2>/dev/null | od -An -tx1 | head -1")
    with open(home_project / "big.bin", "rb") as f:
        f.seek(offset_kib * 1024)
        first = f.read(16)
    assert r.stdout.split() == [f"{b:02x}" for b in first]
    cost = served(big_farm) - before
    # One block (at most 4 MiB) and maybe its neighbour, not 50 MiB.
    assert cost < 9 * MIB, (cost, big_farm.logs())
    assert fetched_mib(helper_jobs(big_farm.helpers[0], 2)[1]) < 9


def test_whole_read_and_mmap_of_large_file(big_farm, home_project):
    data_path = home_project / "big.bin"
    write_random(data_path, 12 * MIB + 12345)
    expected = hashlib.sha256(data_path.read_bytes()).hexdigest()
    r = run_sh(big_farm, home_project, "sha256sum big.bin")
    assert r.stdout.split()[0] == expected, big_farm.logs()
    # mmap goes through the page cache, i.e. the same block reads.
    (home_project / "mm.py").write_text(
        "import mmap, zlib\n"
        "with open('big.bin', 'rb') as f:\n"
        "    m = mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ)\n"
        "    print(m[5_000_000:5_000_004].hex(), zlib.crc32(m))\n")
    if os.path.exists("/usr/bin/python3"):
        r = big_farm.run([big_farm.wrapper(), "python3", "-I", "-S", "mm.py"], cwd=home_project, **python_env())
        raw = data_path.read_bytes()
        assert r.stdout.split() == [raw[5_000_000:5_000_004].hex(), str(zlib.crc32(raw))], big_farm.logs()
        assert len(big_farm.daemon.jobs("exec")) == 2, big_farm.logs()


def test_changed_large_file_reuses_unchanged_blocks(big_farm, home_project):
    data_path = home_project / "big.bin"
    write_random(data_path, 40 * MIB)
    run_sh(big_farm, home_project, "sha256sum big.bin")
    first = served(big_farm)
    assert first > 40 * MIB, "the first read ships the whole file"

    # Change a few bytes in the middle and insert some near the start.
    raw = bytearray(data_path.read_bytes())
    raw[25 * MIB:25 * MIB + 100] = os.urandom(100)
    raw[3 * MIB:3 * MIB] = b"inserted"
    data_path.write_bytes(bytes(raw))
    r = run_sh(big_farm, home_project, "sha256sum big.bin")
    assert r.stdout.split()[0] == hashlib.sha256(raw).hexdigest(), big_farm.logs()
    second = served(big_farm) - first
    # Only the blocks around the two edits travel again.
    assert second < 12 * MIB, (second, big_farm.logs())
    assert re.search(r"blocks \d+ fetched / [1-9]\d* cached", helper_jobs(big_farm.helpers[0], 2)[1])
