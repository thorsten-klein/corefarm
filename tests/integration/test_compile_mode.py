"""Compile mode: preprocess locally, compile on a helper (works across OSes)."""

import pytest

from conftest import NSRC, app_output


@pytest.fixture
def compile_farm(farm, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    return farm


def test_build_matches_local(compile_farm, project, reference_output):
    compile_farm.make(project)
    assert app_output(project) == reference_output
    jobs = compile_farm.daemon.jobs("compile")
    assert len(jobs) == NSRC, compile_farm.logs()
    assert not compile_farm.daemon.lines("fallback")


def test_compile_error_is_reported_after_local_retry(compile_farm, project):
    (project / "src" / "math.c").write_text("int broken( {\n")
    r = compile_farm.make(project, check=False)
    assert r.returncode != 0
    assert "math.c" in r.stderr
    assert "error" in r.stderr
    # A remote failure runs once more locally; that run's diagnostics count.
    falls = compile_farm.daemon.lines("fallback")
    assert len(falls) == 1, compile_farm.logs()
    assert "remote failed, local retry" in falls[0]


def test_link_and_non_compile_steps_stay_local(compile_farm, project):
    compile_farm.make(project)
    # Only `-c` steps go remote: the link step (g++ objs -o app) does not.
    assert all("app" not in l for l in compile_farm.daemon.lines("remote"))


def test_local_slots_only(farm, project, reference_output, needs_make):
    farm.start(local_slots=4)
    farm.make(project)
    assert app_output(project) == reference_output
    assert len(farm.daemon.lines("local")) == NSRC
    assert not farm.daemon.lines("remote")


def test_unreachable_helper_falls_back_to_local(farm, project, reference_output, needs_make):
    from conftest import Daemon, free_port

    farm.daemon = Daemon(farm.bin_dir, farm.root, [(f"127.0.0.1:{free_port()}", 4)], local_slots=0)
    farm.make(project)
    assert app_output(project) == reference_output
    assert not farm.daemon.lines("remote")
    assert "unreachable" in farm.daemon.text()


def test_jobs_spread_over_helpers(farm, project, needs_make):
    a = farm.helper(sandbox=False, slots=1)
    b = farm.helper(sandbox=False, slots=1)
    farm.start()
    farm.make(project)
    used = {addr for addr in (a.addr, b.addr) if any(addr in l for l in farm.daemon.lines("remote"))}
    assert len(farm.daemon.lines("remote")) == NSRC
    assert used == {a.addr, b.addr}, farm.logs()
