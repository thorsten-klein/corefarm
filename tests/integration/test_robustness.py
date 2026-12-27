"""corefarm never hangs or breaks a build: stopped helpers, slow helpers,
failures only a helper has, and paths a helper can't see."""

import os
import pathlib
import shutil
import signal
import subprocess
import time

import pytest

from conftest import NSRC, app_output, wait_for

REAL = {name: shutil.which(name) for name in ("gcc", "g++")}


def fake_compilers(directory: pathlib.Path, body: str) -> str:
    """gcc and g++ wrappers that run `body` for compile steps (-c, not -E),
    then the real compiler. Returns a PATH with them first."""
    directory.mkdir(parents=True, exist_ok=True)
    for name, real in REAL.items():
        script = directory / name
        script.write_text(
            "#!/bin/sh\n"
            'case " $* " in *" -E "*) ;; *" -c "*)\n'
            f"{body}\n"
            ";; esac\n"
            f'exec {real} "$@"\n'
        )
        script.chmod(0o755)
    return f"{directory}:{os.environ['PATH']}"


def slow_helper(farm, tmp_path, seconds, slots=4):
    path = fake_compilers(tmp_path / "helper-bin", f"sleep {seconds}")
    return farm.helper(sandbox=False, slots=slots, env={**os.environ, "PATH": path})


@pytest.fixture
def needs_gcc(needs_make):
    if not all(REAL.values()):
        pytest.skip("needs gcc and g++")


def test_stopped_helper_does_not_stall_the_build(farm, project, reference_output, tmp_path, needs_gcc):
    helper = slow_helper(farm, tmp_path, 3)
    farm.start(extra=["--stall-timeout", "3"])
    start = time.monotonic()
    build = subprocess.Popen(
        ["make", "-s", "-j8", f"CC={farm.wrapper()} gcc", f"CXX={farm.wrapper()} g++"],
        cwd=project, env=farm.env(), stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        time.sleep(1.0)
        os.kill(helper.p.pid, signal.SIGSTOP)
        _, err = build.communicate(timeout=60)
    finally:
        os.kill(helper.p.pid, signal.SIGCONT)
    took = time.monotonic() - start
    assert build.returncode == 0, err + farm.logs()
    assert took < 20, f"build took {took:.1f} s\n" + farm.logs()
    assert app_output(project) == reference_output
    assert "no heartbeat for 3 s" in farm.daemon.text(), farm.logs()


def test_late_job_also_runs_locally_and_local_wins(farm, project, reference_output, tmp_path, needs_gcc):
    slow_helper(farm, tmp_path, 30, slots=8)
    farm.start(extra=["--straggler-secs", "1"])
    start = time.monotonic()
    farm.make(project)
    took = time.monotonic() - start
    assert took < 20, f"build took {took:.1f} s\n" + farm.logs()
    assert app_output(project) == reference_output
    # The daemon notes the local win right after the wrapper exits.
    falls = wait_for(lambda: len(farm.daemon.lines("fallback")) == NSRC and farm.daemon.lines("fallback"),
                     "local wins to be logged", timeout=5)
    assert all("local run finished first" in l for l in falls), farm.logs()


def test_late_job_remote_wins_and_local_run_is_killed(farm, project, reference_output, tmp_path, needs_gcc):
    slow_helper(farm, tmp_path, 4, slots=8)
    farm.start(extra=["--straggler-secs", "1"])
    # The local compiler is slower still, so the remote result comes first.
    local_path = fake_compilers(tmp_path / "local-bin", "sleep 40.25")
    start = time.monotonic()
    farm.make(project, PATH=local_path)
    took = time.monotonic() - start
    assert took < 30, f"build took {took:.1f} s\n" + farm.logs()
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("remote")) == NSRC, farm.logs()
    assert len(farm.daemon.lines("speculate")) == NSRC, farm.logs()
    assert not farm.daemon.lines("fallback"), farm.logs()
    left = subprocess.run(["pgrep", "-f", "sleep 40.25"], capture_output=True, text=True).stdout
    assert left == "", "local runs that lost must be killed"


def failing_helper(farm, tmp_path):
    path = fake_compilers(tmp_path / "helper-bin", "echo 'helper-only failure' >&2; exit 1")
    return farm.helper(sandbox=False, env={**os.environ, "PATH": path})


def test_remote_failure_is_retried_locally(farm, project, reference_output, tmp_path, needs_gcc):
    failing_helper(farm, tmp_path)
    farm.start()
    r = farm.make(project)
    assert app_output(project) == reference_output
    assert "helper-only failure" not in r.stderr
    falls = farm.daemon.lines("fallback")
    assert len(falls) == NSRC, farm.logs()
    assert all("remote failed, local retry" in l for l in falls), farm.logs()


def test_local_retry_can_be_switched_off(farm, project, tmp_path, needs_gcc):
    failing_helper(farm, tmp_path)
    farm.start(env={**os.environ, "COREFARM_RETRY_FAILED_LOCALLY": "0"})
    r = farm.make(project, check=False)
    assert r.returncode != 0
    assert "helper-only failure" in r.stderr
    assert not farm.daemon.lines("fallback"), farm.logs()


def test_sources_in_tmp_outside_the_project_stay_local(farm, tmp_path, needs_sandbox, needs_gcc):
    farm.helper()
    farm.start()
    src = tmp_path / "ws" / "src"
    src.mkdir(parents=True)
    (src / "a.c").write_text("int a(void) { return 1; }\n")
    build = tmp_path / "build"
    build.mkdir()
    farm.run([farm.wrapper(), "gcc", "-c", "../ws/src/a.c", "-o", "a.o"], cwd=build)
    farm.run([farm.wrapper(), "gcc", "-c", str(src / "a.c"), "-o", "b.o"], cwd=build)
    assert (build / "a.o").exists()
    assert (build / "b.o").exists()
    falls = farm.daemon.lines("fallback")
    assert len(falls) == 2, farm.logs()
    assert all("private to each machine" in l for l in falls), farm.logs()
    assert not farm.daemon.jobs("exec")
