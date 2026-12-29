"""Fixtures for corefarm integration tests.

Each test gets real processes: one or more `corefarm-helper`s, a `corefarmd`,
and builds run through the `corefarm` wrapper, all on this machine.

Set COREFARM_BIN to a directory with prebuilt binaries to skip `cargo build`.
"""

import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

import pytest

# Tests start their own daemons; the wrapper must not start one in the
# background (test_doctor.py turns it on where it tests exactly that).
os.environ["COREFARM_AUTOSTART"] = "0"

ROOT = pathlib.Path(__file__).resolve().parents[2]
SAMPLE = ROOT / "tests" / "e2e" / "sample"
EXE = ".exe" if os.name == "nt" else ""
IS_LINUX = sys.platform.startswith("linux")


# --------------------------------------------------------------------------
# Binaries
# --------------------------------------------------------------------------

@pytest.fixture(scope="session")
def bin_dir() -> pathlib.Path:
    if os.environ.get("COREFARM_BIN"):
        return pathlib.Path(os.environ["COREFARM_BIN"]).resolve()
    subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=ROOT, check=True)
    return ROOT / "target" / "release"


def binary(bin_dir: pathlib.Path, name: str) -> str:
    return str(bin_dir / (name + EXE))


# --------------------------------------------------------------------------
# Processes
# --------------------------------------------------------------------------

def wait_for(cond, what, timeout=15.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = cond()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {what}")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


# Tests don't ask GitHub for releases.
os.environ["COREFARM_RELEASE_URL"] = "http://127.0.0.1:9/"


class Proc:
    """A background process whose stderr goes to a log file."""

    def __init__(self, name: str, argv: list, log: pathlib.Path, env=None):
        self.name = name
        self.log = log
        self._fh = open(log, "w")
        self.p = subprocess.Popen(argv, stderr=self._fh, stdout=subprocess.DEVNULL, env=env)

    def text(self) -> str:
        return self.log.read_text(errors="replace")

    def stop(self):
        if self.p.poll() is None:
            self.p.terminate()
            try:
                self.p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()
        self._fh.close()

    @property
    def alive(self) -> bool:
        return self.p.poll() is None


class Helper(Proc):
    def __init__(self, bin_dir, workdir: pathlib.Path, slots=2, sandbox=True, tls=None, extra=(), env=None):
        workdir.mkdir(parents=True, exist_ok=True)
        argv = [binary(bin_dir, "corefarm-helper"), "--listen", "127.0.0.1:0", "--slots", str(slots),
                "--workdir", str(workdir)]
        if not sandbox:
            argv.append("--no-sandbox")
        if tls:
            argv += ["--tls", str(tls)]
        argv += list(extra)
        self.slots = slots
        super().__init__(f"helper-{workdir.name}", argv, workdir.parent / f"{workdir.name}.log", env=env)
        m = wait_for(lambda: re.search(r"listening on (\S+) \(.*sandbox: (\w+)", self.text()),
                     f"{self.name} to listen")
        self.addr = m.group(1)
        self.sandbox = m.group(2) == "yes"


class Coordinator(Proc):
    def __init__(self, bin_dir, workdir: pathlib.Path, tls=None, extra=()):
        workdir.mkdir(parents=True, exist_ok=True)
        argv = [binary(bin_dir, "corefarm-coordinator"), "--listen", "127.0.0.1:0", "--ui", "127.0.0.1:0",
                "--state", str(workdir / "coordinator.json")]
        if tls:
            argv += ["--tls", str(tls)]
        argv += list(extra)
        super().__init__("coordinator", argv, workdir / "coordinator.log")
        m = wait_for(lambda: re.search(r"listening on (\S+) .*web UI on http://(\S+)/", self.text()),
                     "coordinator to listen")
        self.addr, self.ui = m.group(1), m.group(2)

    def raw(self, path, body=None, header=True, headers=None):
        """GET (body None) or POST JSON; returns (status, headers, body bytes)."""
        import json
        import urllib.error
        import urllib.request
        req = urllib.request.Request(f"http://{self.ui}{path}")
        if body is not None:
            req.data = json.dumps(body).encode()
            req.add_header("Content-Type", "application/json")
            if header:
                req.add_header("X-Corefarm", "1")
        for k, v in (headers or {}).items():
            req.add_header(k, v)
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, r.headers, r.read()
        except urllib.error.HTTPError as e:
            return e.code, e.headers, e.read()

    def api(self, path, body=None, header=True, headers=None):
        """GET (body None) or POST JSON to the web API; returns (status, json)."""
        import json
        status, _, data = self.raw(path, body, header, headers)
        return status, json.loads(data or b"null")

    def state(self):
        return self.api("/api/state")[1]


class Daemon(Proc):
    def __init__(self, bin_dir, workdir: pathlib.Path, helpers, local_slots=0, tls=None, exports=(), extra=(),
                 coordinator=None, env=None, log_name="corefarmd.log"):
        # Unix socket paths are limited to ~104 bytes (macOS), and pytest's
        # temp directories can be longer, so the socket gets a short home.
        self.endpoint = (f"127.0.0.1:{free_port()}" if os.name == "nt"
                         else str(pathlib.Path(tempfile.mkdtemp(prefix="cf-", dir="/tmp")) / "d.sock"))
        argv = [binary(bin_dir, "corefarmd"), "--socket", self.endpoint, "--local-slots", str(local_slots)]
        for h, slots in helpers:
            argv += ["--helper", f"{h}={slots}"]
        for e in exports:
            argv += ["--export", str(e)]
        if tls:
            argv += ["--tls", str(tls)]
        if coordinator:
            argv += ["--coordinator", coordinator]
        argv += list(extra)
        super().__init__("corefarmd", argv, workdir / log_name, env=env)
        wait_for(lambda: "listening on" in self.text() or not self.alive, "corefarmd to listen")
        assert self.alive, self.text()

    def lines(self, kind: str) -> list:
        """Log lines of one kind: 'remote', 'local' or 'fallback'."""
        return [l for l in self.text().splitlines() if l.startswith(f"[corefarmd] {kind} ")]

    def jobs(self, mode: str) -> list:
        """'remote' lines of one mode: 'exec' or 'compile'."""
        return [l for l in self.lines("remote") if f" {mode} " in l]

    def served_kib(self) -> int:
        return sum(int(m) for m in re.findall(r"served (\d+) KiB", self.text()))


class Farm:
    """Helpers + daemon on this machine, plus helpers to run builds through them."""

    def __init__(self, bin_dir, root: pathlib.Path):
        self.bin_dir = bin_dir
        self.root = root
        self.helpers = []
        self.daemon = None
        self.coordinator = None

    def helper(self, **kw) -> Helper:
        h = Helper(self.bin_dir, self.root / f"h{len(self.helpers)}", **kw)
        self.helpers.append(h)
        return h

    def coord(self, **kw) -> Coordinator:
        self.coordinator = Coordinator(self.bin_dir, self.root / "coord", **kw)
        return self.coordinator

    def start(self, local_slots=0, static_helpers=True, **kw) -> Daemon:
        helpers = [(h.addr, h.slots) for h in self.helpers] if static_helpers else []
        self.daemon = Daemon(self.bin_dir, self.root, helpers, local_slots, **kw)
        return self.daemon

    def env(self, **extra) -> dict:
        env = dict(os.environ)
        env.pop("LD_PRELOAD", None)
        env["COREFARM_SOCKET"] = self.daemon.endpoint
        env["COREFARM_VERBOSE"] = "1"
        env.update(extra)
        return env

    def wrapper(self) -> str:
        return binary(self.bin_dir, "corefarm")

    def run(self, argv, cwd, check=True, **env_extra) -> subprocess.CompletedProcess:
        # No stdin: corefarm keeps tools that might read it local, and the
        # suite shouldn't depend on how pytest itself was started.
        r = subprocess.run(argv, cwd=cwd, env=self.env(**env_extra), capture_output=True, text=True,
                           stdin=subprocess.DEVNULL)
        if check and r.returncode != 0:
            raise AssertionError(f"{argv} exited {r.returncode}\nstdout:\n{r.stdout}\nstderr:\n{r.stderr}\n"
                                 + self.logs())
        return r

    def make(self, project, *args, intercept=False, check=True, **env):
        """Builds the sample project: via CC=corefarm, or via `corefarm run` (interception)."""
        if intercept:
            argv = [self.wrapper(), "run", "--", "make", "-s", "-j8", *args]
        else:
            argv = ["make", "-s", "-j8", f"CC={self.wrapper()} gcc", f"CXX={self.wrapper()} g++", *args]
        return self.run(argv, cwd=project, check=check, **env)

    def logs(self) -> str:
        out = []
        for p in self.helpers + [x for x in (self.daemon, self.coordinator) if x]:
            out.append(f"--- {p.name} log\n{p.text()}")
        return "\n".join(out)

    def stop(self):
        for p in [x for x in (self.daemon, self.coordinator) if x] + self.helpers:
            p.stop()


@pytest.fixture
def farm(bin_dir, tmp_path, request):
    f = Farm(bin_dir, tmp_path)
    yield f
    f.stop()
    if request.node.rep_call.failed if hasattr(request.node, "rep_call") else False:
        print(f.logs())


@pytest.hookimpl(tryfirst=True, hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    rep = outcome.get_result()
    setattr(item, "rep_" + rep.when, rep)


# --------------------------------------------------------------------------
# Projects
# --------------------------------------------------------------------------

def copy_sample(dest: pathlib.Path) -> pathlib.Path:
    shutil.copytree(SAMPLE, dest)
    # A .git marker makes the copy its own project root (what corefarmd exports).
    (dest / ".git").mkdir()
    return dest


@pytest.fixture
def project(tmp_path) -> pathlib.Path:
    """The sample project under /tmp (pytest's tmp_path)."""
    return copy_sample(tmp_path / "proj")


@pytest.fixture
def home_project():
    """The sample project outside /tmp, to cover the common layout."""
    base = ROOT / "target" / "it-projects"
    base.mkdir(parents=True, exist_ok=True)
    d = pathlib.Path(tempfile.mkdtemp(dir=base))
    yield copy_sample(d / "proj")
    shutil.rmtree(d, ignore_errors=True)


@pytest.fixture(scope="session")
def reference_output(tmp_path_factory) -> str:
    """Output of the sample app built without corefarm."""
    d = copy_sample(tmp_path_factory.mktemp("ref") / "proj")
    subprocess.run(["make", "-s", "-j4"], cwd=d, check=True)
    return subprocess.run([str(d / "build" / "app")], capture_output=True, text=True, check=True).stdout


def app_output(project: pathlib.Path) -> str:
    return subprocess.run([str(project / "build" / "app")], capture_output=True, text=True, check=True).stdout


NSRC = len(list((SAMPLE / "src").iterdir()))


# --------------------------------------------------------------------------
# Capabilities
# --------------------------------------------------------------------------

@pytest.fixture(scope="session")
def sandbox_available(bin_dir, tmp_path_factory) -> bool:
    if not IS_LINUX:
        return False
    h = Helper(bin_dir, tmp_path_factory.mktemp("probe") / "h", slots=1)
    try:
        return h.sandbox
    finally:
        h.stop()


@pytest.fixture
def needs_sandbox(sandbox_available):
    if not sandbox_available:
        if os.environ.get("COREFARM_REQUIRE_SANDBOX"):
            pytest.fail("COREFARM_REQUIRE_SANDBOX is set, but the helper reports no sandbox")
        pytest.skip("sandboxed exec not available here (needs Linux with user namespaces, FUSE, overlayfs)")


@pytest.fixture
def needs_make():
    if not shutil.which("make") or not shutil.which("gcc"):
        pytest.skip("needs make and gcc")
