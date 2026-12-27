"""Result cache: ccache-style keys (compiler, options, preprocessed source)."""

import subprocess

import pytest

from conftest import NSRC, app_output


@pytest.fixture
def cache_env(tmp_path):
    return {"COREFARM_CACHE": "1", "COREFARM_CACHE_DIR": str(tmp_path / "cache")}


@pytest.fixture
def local_farm(farm, needs_make):
    # Local slots only: keeps these tests independent of helpers.
    farm.start(local_slots=4)
    return farm


def objects(project):
    return {p.name: p.read_bytes() for p in sorted((project / "build").glob("*.o"))}


def rebuild(farm, project, *args, **env):
    farm.make(project, "clean", **env)
    return farm.make(project, *args, **env)


def test_second_build_is_served_from_cache(local_farm, project, reference_output, cache_env):
    local_farm.make(project, **cache_env)
    first = objects(project)
    assert len(local_farm.daemon.lines("local")) == NSRC
    assert not local_farm.daemon.lines("cached")

    rebuild(local_farm, project, **cache_env)
    assert app_output(project) == reference_output
    assert objects(project) == first
    assert len(local_farm.daemon.lines("cached")) == NSRC, local_farm.logs()
    assert len(local_farm.daemon.lines("local")) == NSRC, "no job ran again"
    # Dependency files come from local preprocessing, also on a hit.
    assert len(list((project / "build").glob("*.d"))) == NSRC


def test_changed_source_misses_only_itself(local_farm, project, cache_env):
    local_farm.make(project, **cache_env)
    math_c = project / "src" / "math.c"
    math_c.write_text(math_c.read_text() + "\nint corefarm_extra(void) { return 42; }\n")
    rebuild(local_farm, project, **cache_env)
    cached = local_farm.daemon.lines("cached")
    assert len(cached) == NSRC - 1, local_farm.logs()
    assert not any("math.c" in l for l in cached)


def test_comment_only_change_still_hits(local_farm, project, cache_env):
    # Comments vanish in preprocessing, but line numbers must not move.
    local_farm.make(project, **cache_env)
    src = project / "src" / "strutil.c"
    lines = src.read_text().splitlines()
    lines[0] = lines[0] + " /* touched */"
    src.write_text("\n".join(lines) + "\n")
    rebuild(local_farm, project, **cache_env)
    assert len(local_farm.daemon.lines("cached")) == NSRC, local_farm.logs()


def test_different_options_miss(local_farm, project, cache_env):
    local_farm.make(project, **cache_env)
    rebuild(local_farm, project, "CFLAGS=-O1", **cache_env)
    assert not local_farm.daemon.lines("cached")


def test_warnings_are_replayed_once(local_farm, project, cache_env):
    src = project / "src" / "math.c"
    src.write_text(src.read_text() + "\nstatic int corefarm_unused;\n")
    first = local_farm.make(project, **cache_env)
    assert first.stderr.count("corefarm_unused") >= 1
    second = rebuild(local_farm, project, **cache_env)
    assert len(local_farm.daemon.lines("cached")) == NSRC
    assert second.stderr.count("corefarm_unused") == first.stderr.count("corefarm_unused")


def test_failed_compiles_are_not_cached(local_farm, project, cache_env):
    (project / "src" / "math.c").write_text("int broken( {\n")
    for _ in range(2):
        r = local_farm.make(project, check=False, **cache_env)
        assert r.returncode != 0
        assert "math.c" in r.stderr
    assert not any("math.c" in l for l in local_farm.daemon.lines("cached"))


def test_coverage_builds_are_not_cached(local_farm, project, cache_env, tmp_path):
    # Objects only: the sample's link step doesn't pass --coverage.
    local_farm.make(project, "CFLAGS=-O0 --coverage", "build/math.o", "build/main.o", **cache_env)
    assert (project / "build" / "math.gcno").exists()
    assert not (tmp_path / "cache").exists() or not any((tmp_path / "cache").rglob("*"))


def test_cache_off_by_default(local_farm, project, tmp_path):
    local_farm.make(project, COREFARM_CACHE_DIR=str(tmp_path / "cache"))
    rebuild(local_farm, project, COREFARM_CACHE_DIR=str(tmp_path / "cache"))
    assert not local_farm.daemon.lines("cached")
    assert not (tmp_path / "cache").exists()


def test_cache_works_without_daemon(farm, project, tmp_path, cache_env, needs_make):
    env = dict(cache_env, COREFARM_SOCKET=str(tmp_path / "nobody.sock"))
    farm.daemon = None
    for _ in range(2):
        r = subprocess.run(["make", "-s", "clean"], cwd=project, capture_output=True, text=True)
        r = subprocess.run(["make", "-s", "-j4", f"CC={farm.wrapper()} gcc", f"CXX={farm.wrapper()} g++"],
                           cwd=project, env={**farm_env(), **env, "COREFARM_VERBOSE": "1"},
                           capture_output=True, text=True)
        assert r.returncode == 0, r.stderr
    assert r.stderr.count("cache hit") == NSRC, r.stderr


def farm_env():
    import os
    env = dict(os.environ)
    env.pop("LD_PRELOAD", None)
    return env


def test_remote_misses_are_stored(farm, project, cache_env, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    farm.make(project, **cache_env)
    assert len(farm.daemon.jobs("compile")) == NSRC
    rebuild(farm, project, **cache_env)
    assert len(farm.daemon.lines("cached")) == NSRC
    assert len(farm.daemon.jobs("compile")) == NSRC, "nothing was sent again"


def test_exec_mode_misses_are_stored(farm, home_project, cache_env, needs_sandbox, needs_make):
    farm.helper()
    farm.start()
    farm.make(home_project, **cache_env)
    assert len(farm.daemon.jobs("exec")) == NSRC
    rebuild(farm, home_project, **cache_env)
    assert len(farm.daemon.lines("cached")) == NSRC, farm.logs()


def test_cache_command(farm, project, cache_env, needs_make):
    farm.start(local_slots=4)
    farm.make(project, **cache_env)
    stats = farm.run([farm.wrapper(), "cache", "stats"], cwd=project, **cache_env).stdout
    assert f"entries:   {NSRC}" in stats
    assert "enabled:   yes" in stats
    farm.run([farm.wrapper(), "cache", "clear"], cwd=project, **cache_env)
    stats = farm.run([farm.wrapper(), "cache", "stats"], cwd=project, **cache_env).stdout
    assert "entries:   0" in stats
