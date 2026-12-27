"""Zero configuration for a cross-GCC user: compilers outside PATH are
intercepted by name, their toolchain is exported automatically, multi-repo
workspaces are one project, and what can't work says how to fix it.

The fake SDK and workspaces live outside /tmp: the sandbox keeps /tmp private
to each job, apart from a project living there."""

import os
import pathlib
import shutil
import subprocess
import tempfile

import pytest

from conftest import NSRC, ROOT, SAMPLE, app_output


@pytest.fixture
def fake_home():
    """A home directory outside /tmp holding a cross SDK whose compilers are
    shell wrappers around the host gcc (not in PATH)."""
    base = ROOT / "target" / "it-projects"
    base.mkdir(parents=True, exist_ok=True)
    home = pathlib.Path(tempfile.mkdtemp(dir=base)).resolve() / "home"
    sdk = home / "sdk-1.0" / "arm-none-eabi"
    (sdk / "bin").mkdir(parents=True)
    (sdk / "include").mkdir()
    (sdk / "include" / "sdk_types.h").write_text("#define SDK_VERSION 1\n")
    for name in ("gcc", "g++"):
        p = sdk / "bin" / f"arm-none-eabi-{name}"
        p.write_text(f'#!/bin/sh\nexec /usr/bin/{name} -I{sdk}/include "$@"\n')
        p.chmod(0o755)
    yield home
    shutil.rmtree(home.parent, ignore_errors=True)


def sdk_bin(home: pathlib.Path) -> pathlib.Path:
    return home / "sdk-1.0" / "arm-none-eabi" / "bin"


def write_config(home: pathlib.Path, text: str) -> pathlib.Path:
    cfg = home / "config.toml"
    cfg.write_text(text)
    return cfg


def start(farm, home, config=None):
    env = dict(os.environ, HOME=str(home))
    env.pop("COREFARM_CONFIG", None)
    if config is not None:
        env["COREFARM_CONFIG"] = str(config)
    farm.helper()
    return farm.start(env=env)


def cross_make(farm, project, home, *extra, **env):
    b = sdk_bin(home)
    argv = [farm.wrapper(), "run", "--", "make", "-s", "-j8",
            f"CC={b / 'arm-none-eabi-gcc'}", f"CXX={b / 'arm-none-eabi-g++'}", *extra]
    return farm.run(argv, cwd=project, **env)


def make_project(parent: pathlib.Path, name="proj") -> pathlib.Path:
    dest = parent / name
    shutil.copytree(SAMPLE, dest)
    (dest / ".git").mkdir()
    return dest


def test_cross_compiler_outside_path_is_intercepted_and_exported(farm, needs_sandbox, needs_make, fake_home,
                                                                   reference_output):
    d = start(farm, fake_home)
    project = make_project(fake_home / "work")
    r = cross_make(farm, project, fake_home)
    assert app_output(project) == reference_output
    assert len(d.jobs("exec")) == NSRC, farm.logs()
    assert "toolchain " in d.text(), d.text()
    assert "sdk-1.0" in d.text(), d.text()
    assert f"{NSRC} remote" in r.stderr, r.stderr


def test_unexported_toolchain_says_what_to_add(farm, needs_sandbox, needs_make, fake_home, reference_output):
    cfg = write_config(fake_home, "[daemon]\nauto_export_toolchain = false\n")
    d = start(farm, fake_home, cfg)
    project = make_project(fake_home / "work")
    r = cross_make(farm, project, fake_home)
    assert app_output(project) == reference_output
    assert not d.jobs("exec"), farm.logs()
    falls = d.lines("fallback")
    assert len(falls) == NSRC, farm.logs()
    assert all("not exported" in l for l in falls), farm.logs()
    assert 'add `exports = ["~/sdk-1.0"]` to [daemon] in' in d.text(), d.text()
    assert "~/sdk-1.0" in r.stderr, r.stderr


def test_home_relative_export_in_config(farm, needs_sandbox, needs_make, fake_home):
    cfg = write_config(fake_home, '[daemon]\nauto_export_toolchain = false\nexports = ["~/sdk-1.0"]\n')
    d = start(farm, fake_home, cfg)
    project = make_project(fake_home / "work")
    cross_make(farm, project, fake_home)
    assert len(d.jobs("exec")) == NSRC, farm.logs()


def test_per_build_export(farm, needs_sandbox, needs_make, fake_home):
    cfg = write_config(fake_home, "[daemon]\nauto_export_toolchain = false\n")
    d = start(farm, fake_home, cfg)
    project = make_project(fake_home / "work")
    cross_make(farm, project, fake_home, COREFARM_EXPORT=str(fake_home / "sdk-1.0"))
    assert len(d.jobs("exec")) == NSRC, farm.logs()


def make_workspace(home: pathlib.Path) -> pathlib.Path:
    """ws/app (the sample, a repo) uses a header from ws/os (another repo)."""
    ws = home / "ws"
    app = make_project(ws, "app")
    os_inc = ws / "os" / "include"
    os_inc.mkdir(parents=True)
    (ws / "os" / ".git").mkdir()
    (os_inc / "os.h").write_text("#define OS_READY 1\n")
    return app


def ws_cflags(app: pathlib.Path) -> str:
    return f"CFLAGS=-O2 -I{app.parent / 'os' / 'include'} -include os.h"


def test_multi_repo_workspace_is_one_project(farm, needs_sandbox, needs_make, fake_home):
    d = start(farm, fake_home)
    app = make_workspace(fake_home)
    cross_make(farm, app, fake_home, ws_cflags(app))
    assert len(d.jobs("exec")) == NSRC, farm.logs()
    assert f"project {app.parent} (found by: workspace" in d.text(), d.text()


def test_workspace_detection_off_falls_back_with_hint(farm, needs_sandbox, needs_make, fake_home):
    cfg = write_config(fake_home, "[daemon]\ndetect_workspace = false\n")
    d = start(farm, fake_home, cfg)
    app = make_workspace(fake_home)
    cross_make(farm, app, fake_home, ws_cflags(app))
    assert not d.jobs("exec"), farm.logs()
    assert f"If {app.parent} is your workspace, mark it with an empty .corefarm-root" in d.text(), d.text()


def test_root_marker_file(farm, needs_sandbox, needs_make, fake_home):
    cfg = write_config(fake_home, "[daemon]\ndetect_workspace = false\n")
    d = start(farm, fake_home, cfg)
    app = make_workspace(fake_home)
    (app.parent / ".corefarm-root").write_text("")
    cross_make(farm, app, fake_home, ws_cflags(app))
    assert len(d.jobs("exec")) == NSRC, farm.logs()
    assert "(found by: .corefarm-root)" in d.text(), d.text()


def test_project_root_from_environment(farm, needs_sandbox, needs_make, fake_home):
    cfg = write_config(fake_home, "[daemon]\ndetect_workspace = false\n")
    d = start(farm, fake_home, cfg)
    app = make_workspace(fake_home)
    cross_make(farm, app, fake_home, ws_cflags(app), COREFARM_PROJECT_ROOT=str(app.parent))
    assert len(d.jobs("exec")) == NSRC, farm.logs()


def run_sh(farm, cwd, script, **env_extra):
    env = farm.env(**env_extra)
    for k in ("MAKEFLAGS", "CMAKE_BUILD_PARALLEL_LEVEL"):
        if k not in env_extra:
            env.pop(k, None)
    return subprocess.run([farm.wrapper(), "run", "--", "sh", "-c", script], cwd=cwd, env=env,
                          capture_output=True, text=True, stdin=subprocess.DEVNULL)


def test_run_sets_parallelism_from_helper_slots(farm, tmp_path):
    farm.helper(sandbox=False)
    farm.start(local_slots=3)
    r = run_sh(farm, tmp_path, "echo $MAKEFLAGS $CMAKE_BUILD_PARALLEL_LEVEL")
    assert r.returncode == 0, r.stderr
    assert r.stdout.split() == ["-j5", "5"], r.stdout
    # Nothing was compiled: the summary says what is intercepted.
    assert "no compiler calls were intercepted" in r.stderr, r.stderr


def test_run_keeps_user_parallelism(farm, tmp_path):
    farm.helper(sandbox=False)
    farm.start(local_slots=3)
    r = run_sh(farm, tmp_path, "echo $MAKEFLAGS", MAKEFLAGS="-j2")
    assert r.stdout.strip() == "-j2", r.stdout
