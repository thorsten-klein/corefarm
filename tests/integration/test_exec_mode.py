"""Exec mode: the original command runs in a sandbox on the helper, reading the
initiator's files on demand. Linux only (user namespaces, FUSE, overlayfs)."""

import os
import pathlib
import shutil
import subprocess

import pytest

from conftest import NSRC, app_output

# Tools from system directories only: a user's own wrappers (say, in ~/bin)
# would rightly make the job fall back, since home isn't exported.
SYSTEM_PATH = "/usr/local/bin:/usr/bin:/bin"


@pytest.fixture
def exec_farm(farm, needs_sandbox, needs_make):
    farm.helper()
    farm.start()
    return farm


def objects(project: pathlib.Path) -> dict:
    return {p.name: p.read_bytes() for p in sorted((project / "build").glob("*.o"))}


def test_home_project_build_is_identical_to_local(exec_farm, home_project, reference_output):
    exec_farm.make(home_project)
    assert app_output(home_project) == reference_output
    assert len(exec_farm.daemon.jobs("exec")) == NSRC, exec_farm.logs()
    remote = objects(home_project)

    # Same directory, so even debug info (DW_AT_comp_dir) has to match.
    subprocess.run(["make", "-s", "clean"], cwd=home_project, check=True)
    subprocess.run(["make", "-s", "-j4"], cwd=home_project, check=True, capture_output=True)
    assert objects(home_project) == remote


def test_project_under_tmp(exec_farm, project, reference_output):
    exec_farm.make(project)
    assert app_output(project) == reference_output
    assert len(exec_farm.daemon.jobs("exec")) == NSRC, exec_farm.logs()
    # Dependency files written next to the objects come back too.
    assert sorted(p.name for p in (project / "build").glob("*.d")) == sorted(
        p.stem + ".d" for p in (project / "src").iterdir())


def test_second_build_reuses_helper_cache(exec_farm, home_project):
    exec_farm.make(home_project)
    first = exec_farm.daemon.served_kib()
    assert first > 1024, "the first build should have shipped the toolchain"
    exec_farm.make(home_project, "clean")
    exec_farm.make(home_project)
    second = exec_farm.daemon.served_kib() - first
    # Only the project's own sources travel again.
    assert second < first / 50, (first, second)


def test_path_entry_behind_a_link(exec_farm, home_project, reference_output):
    """gcc looks for `as` in each PATH folder. ~/.nix-profile is a link to one."""
    outside = home_project.parent / "outside"
    (outside / "bin").mkdir(parents=True)
    link = home_project.parent / "profile"
    link.symlink_to(outside)
    broken = home_project.parent / "broken"
    broken.symlink_to(home_project.parent / "gone")
    exec_farm.make(home_project, PATH=f"{link}/bin:{broken}/bin:{SYSTEM_PATH}")
    assert app_output(home_project) == reference_output
    assert len(exec_farm.daemon.jobs("exec")) == NSRC, exec_farm.logs()


def test_unexported_include_falls_back(exec_farm, home_project, reference_output):
    outside = home_project.parent / "outside"
    outside.mkdir()
    (outside / "extra.h").write_text("#define EXTRA 1\n")
    exec_farm.make(home_project, f"CFLAGS=-O2 -I{outside} -include extra.h")
    assert app_output(home_project) == reference_output
    falls = exec_farm.daemon.lines("fallback")
    assert len(falls) == NSRC, exec_farm.logs()
    assert all("not exported" in l for l in falls), exec_farm.logs()
    assert not exec_farm.daemon.jobs("exec")


def test_unused_unexported_include_dir_is_harmless(exec_farm, home_project):
    # Searching a directory for headers it doesn't have reveals nothing.
    outside = home_project.parent / "outside"
    outside.mkdir()
    (outside / "unrelated.h").write_text("")
    exec_farm.make(home_project, f"CFLAGS=-O2 -I{outside}")
    assert len(exec_farm.daemon.jobs("exec")) == NSRC, exec_farm.logs()


def test_exported_include_goes_remote(farm, home_project, needs_sandbox, needs_make):
    outside = home_project.parent / "outside"
    outside.mkdir()
    (outside / "extra.h").write_text("#define EXTRA 1\n")
    farm.helper()
    farm.start(exports=[outside])
    farm.make(home_project, f"CFLAGS=-O2 -I{outside} -include extra.h")
    assert len(farm.daemon.jobs("exec")) == NSRC, farm.logs()
    assert not farm.daemon.lines("fallback")


@pytest.mark.parametrize("way", ["option", "config", "environment"])
def test_exported_link_goes_remote(farm, home_project, tmp_path, needs_sandbox, needs_make, way):
    """Like /etc/resolv.conf: a link to a file in another directory, here over a second link."""
    etc, run = home_project.parent / "etc", home_project.parent / "run"
    etc.mkdir()
    run.mkdir()
    (run / "real.h").write_text("#define EXTRA 1\n")
    (run / "second.h").symlink_to("real.h")
    link = etc / "extra.h"
    link.symlink_to("../run/second.h")
    (etc / "private.h").write_text("#define PRIVATE 1\n")

    farm.helper()
    config = tmp_path / "config.toml"
    config.write_text(f'[daemon]\nexports = ["{link}"]\n' if way == "config" else "")
    farm.start(exports=[link] if way == "option" else [], extra=["--config", str(config)])
    env = {"COREFARM_EXPORT": str(link)} if way == "environment" else {}
    farm.make(home_project, f"CFLAGS=-O2 -include {link}", **env)
    assert len(farm.daemon.jobs("exec")) == NSRC, farm.logs()
    assert not farm.daemon.lines("fallback"), farm.logs()

    # Files next to the link stay private.
    farm.make(home_project, "clean")
    farm.make(home_project, f"CFLAGS=-O2 -include {etc / 'private.h'}", **env)
    falls = farm.daemon.lines("fallback")
    assert len(falls) == NSRC, farm.logs()
    assert all("not exported" in l for l in falls), farm.logs()


def test_output_outside_project_falls_back(exec_farm, home_project):
    out = home_project.parent / "math.o"
    exec_farm.run([exec_farm.wrapper(), "gcc", "-Iinclude", "-c", "src/math.c", "-o", str(out)], cwd=home_project)
    assert out.exists()
    falls = exec_farm.daemon.lines("fallback")
    assert len(falls) == 1, exec_farm.logs()
    assert "outside project" in falls[0]


def test_output_in_private_tmp_falls_back(exec_farm, home_project, tmp_path):
    out = tmp_path / "math.o"
    exec_farm.run([exec_farm.wrapper(), "gcc", "-Iinclude", "-c", "src/math.c", "-o", str(out)], cwd=home_project)
    assert out.exists()
    falls = exec_farm.daemon.lines("fallback")
    assert len(falls) == 1, exec_farm.logs()
    assert "private to each machine" in falls[0]


def test_arbitrary_command_changes_are_applied(exec_farm, home_project):
    script = (
        "set -e; echo generated > gen.txt; printf '#!/bin/sh\\n' > tool.sh; chmod 755 tool.sh;"
        "rm Makefile; mkdir -p out/deep; echo x > out/deep/f; ln -s gen.txt link;"
        "echo to-stdout; echo to-stderr >&2; exit 3"
    )
    r = exec_farm.run([exec_farm.wrapper(), "sh", "-c", script], cwd=home_project, check=False, COREFARM_EXEC="sh",
                     PATH=SYSTEM_PATH)
    assert r.returncode == 3
    assert r.stdout == "to-stdout\n"
    assert "to-stderr" in r.stderr
    assert (home_project / "gen.txt").read_text() == "generated\n"
    assert (home_project / "tool.sh").stat().st_mode & 0o777 == 0o755
    assert not (home_project / "Makefile").exists()
    assert (home_project / "out" / "deep" / "f").read_text() == "x\n"
    assert os.readlink(home_project / "link") == "gen.txt"
    assert len(exec_farm.daemon.jobs("exec")) == 1, exec_farm.logs()


def test_secrets_are_not_forwarded(exec_farm, home_project):
    r = exec_farm.run([exec_farm.wrapper(), "sh", "-c", "env > env.txt"], cwd=home_project, COREFARM_EXEC="sh",
                      PATH=SYSTEM_PATH,
                      MY_API_TOKEN="hunter2", PLAIN_VAR="visible")
    assert r.returncode == 0
    env = (home_project / "env.txt").read_text()
    assert "PLAIN_VAR=visible" in env
    assert "hunter2" not in env
    assert "COREFARM_" not in env
    assert len(exec_farm.daemon.jobs("exec")) == 1, exec_farm.logs()


def test_no_exec_env_forces_compile_mode(exec_farm, home_project, reference_output):
    exec_farm.make(home_project, COREFARM_NO_EXEC="1")
    assert app_output(home_project) == reference_output
    # The helper can also compile; with exec disabled the daemon uses that.
    assert len(exec_farm.daemon.jobs("compile")) == NSRC, exec_farm.logs()
    assert not exec_farm.daemon.jobs("exec")


def test_helper_without_sandbox_gets_compile_jobs(farm, home_project, needs_make):
    farm.helper(sandbox=False)
    farm.start()
    farm.make(home_project)
    assert len(farm.daemon.jobs("compile")) == NSRC
    assert not farm.daemon.jobs("exec")
    assert shutil.which("make")


@pytest.mark.parametrize("path", ["/etc/locale.alias", "/etc/localtime"])
def test_common_system_file_is_readable(exec_farm, home_project, path):
    """Compilers and Python read them, so without them no job stays remote."""
    if not os.path.exists(path):
        pytest.skip(f"no {path} here")
    exec_farm.run([exec_farm.wrapper(), "sh", "-c", f"cat {path} > out.txt"], cwd=home_project,
                  COREFARM_EXEC="sh", PATH=SYSTEM_PATH)
    assert (home_project / "out.txt").read_bytes() == open(path, "rb").read()
    assert not exec_farm.daemon.lines("fallback"), exec_farm.daemon.text()
    assert exec_farm.daemon.jobs("exec")
