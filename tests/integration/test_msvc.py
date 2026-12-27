"""MSVC-style compiles (`corefarm cl ...`), with clang-cl standing in for cl.exe.

clang-cl understands cl.exe's command line, so on Linux and macOS it can play
both roles: the initiator's "MSVC driver" (preprocessing locally) and the
helper's compiler. Skipped when clang-cl is not installed.
"""

import os
import pathlib
import re
import shutil

import pytest

from conftest import EXE, wait_for


def find_clang_cl():
    if shutil.which("clang-cl"):
        return shutil.which("clang-cl")
    for v in range(30, 10, -1):
        if shutil.which(f"clang-cl-{v}"):
            return shutil.which(f"clang-cl-{v}")
    return None


CLANG_CL = find_clang_cl()
pytestmark = pytest.mark.skipif(CLANG_CL is None or os.name == "nt", reason="needs clang-cl (non-Windows)")

COFF_AMD64 = b"\x64\x86"


@pytest.fixture
def toolbin(tmp_path) -> pathlib.Path:
    """A directory with `clang-cl` (Debian installs it as clang-cl-NN only)."""
    d = tmp_path / "toolbin"
    d.mkdir()
    (d / "clang-cl").symlink_to(CLANG_CL)
    return d


@pytest.fixture
def msvc_project(tmp_path) -> pathlib.Path:
    p = tmp_path / "msproj"
    (p / "inc").mkdir(parents=True)
    (p / "obj").mkdir()
    (p / "inc" / "config.h").write_text("#define FACTOR 3\n")
    (p / "a.c").write_text('#include "config.h"\nint times(int x) { return x * FACTOR; }\n')
    (p / "b.cpp").write_text('#include "config.h"\nstruct S { int v = FACTOR; };\nint get_s() { return S{}.v; }\n')
    (p / "c.c").write_text("int plus_one(int x) { return x + 1; }\n")
    return p


@pytest.fixture
def msvc_farm(farm, toolbin):
    farm.helper(sandbox=False, extra=["--clang-cl", str(toolbin / "clang-cl")])
    farm.start()
    return farm


def env_with(toolbin, **extra):
    return {"PATH": f"{toolbin}{os.pathsep}{os.environ['PATH']}", **extra}


def compile_cmd(farm, *args):
    return [farm.wrapper(), "clang-cl", "/nologo", "/c", *args]


def assert_objects(project, names):
    for n in names:
        data = (project / "obj" / n).read_bytes()
        assert data[:2] == COFF_AMD64, n


def test_helper_advertises_clang_cl(msvc_farm):
    assert re.search(r"MSVC toolchains: clang-cl \d", msvc_farm.helpers[0].text())
    assert "clang-cl" in msvc_farm.daemon.text()


def test_sources_compile_remotely_in_parallel(msvc_farm, msvc_project, toolbin):
    r = msvc_farm.run(compile_cmd(msvc_farm, "/Zi", "/Fdobj\\vc.pdb", "/showIncludes", "/Iinc", "/Foobj/",
                                  "a.c", "b.cpp", "c.c"),
                      cwd=msvc_project, **env_with(toolbin))
    assert_objects(msvc_project, ["a.obj", "b.obj", "c.obj"])
    assert len(msvc_farm.daemon.jobs("compile")) == 3, msvc_farm.logs()
    assert not msvc_farm.daemon.lines("fallback")
    # /showIncludes output comes from local preprocessing.
    assert r.stderr.count("config.h") == 2, r.stderr
    # /Zi became /Z7: no PDB, debug info in the object.
    assert not list(msvc_project.rglob("*.pdb"))
    assert b".debug$S" in (msvc_project / "obj" / "a.obj").read_bytes()


def test_response_file_and_output_name(msvc_farm, msvc_project, toolbin):
    rsp = msvc_project / "args.rsp"
    text = '/O2 /I"inc" /DEXTRA=1\r\n"/Foobj\\renamed.obj" a.c\r\n'
    rsp.write_bytes(b"\xff\xfe" + text.replace("\\", "/").encode("utf-16-le"))
    msvc_farm.run(compile_cmd(msvc_farm, f"@{rsp}"), cwd=msvc_project, **env_with(toolbin))
    assert_objects(msvc_project, ["renamed.obj"])
    assert len(msvc_farm.daemon.jobs("compile")) == 1, msvc_farm.logs()


def test_compile_error_is_reported_from_local_rerun(msvc_farm, msvc_project, toolbin):
    (msvc_project / "c.c").write_text("int broken( {\n")
    r = msvc_farm.run(compile_cmd(msvc_farm, "/Foobj/", "c.c"), cwd=msvc_project, check=False, **env_with(toolbin))
    assert r.returncode != 0
    assert 'c.c' in r.stderr
    assert 'error' in r.stderr
    assert "remote compile of c.c failed; compiling locally" in r.stderr
    assert not (msvc_project / "obj" / "c.obj").exists()


def test_helper_without_toolchain_is_not_used(farm, msvc_project, toolbin):
    farm.helper(sandbox=False, extra=["--clang-cl", "none"])
    farm.start(local_slots=0)
    farm.run(compile_cmd(farm, "/Foobj/", "a.c", "c.c", "/Iinc"), cwd=msvc_project, **env_with(toolbin))
    assert_objects(msvc_project, ["a.obj", "c.obj"])
    assert not farm.daemon.jobs("compile")
    # corefarmd logs a local job when the wrapper hangs up, just after it exits.
    wait_for(lambda: len(farm.daemon.lines("local")) == 2, "two local jobs logged")


def test_local_only_options_run_unchanged(msvc_farm, msvc_project, toolbin):
    r = msvc_farm.run([msvc_farm.wrapper(), "clang-cl", "/nologo", "/E", "/Iinc", "a.c"], cwd=msvc_project,
                      **env_with(toolbin))
    assert "x * 3" in r.stdout
    assert "preprocesses only" in r.stderr
    assert not msvc_farm.daemon.lines("remote")


def test_result_cache(msvc_farm, msvc_project, toolbin, tmp_path):
    env = env_with(toolbin, COREFARM_CACHE="1", COREFARM_CACHE_DIR=str(tmp_path / "cache"))
    cmd = compile_cmd(msvc_farm, "/O2", "/Iinc", "/Foobj/", "a.c", "b.cpp")
    msvc_farm.run(cmd, cwd=msvc_project, **env)
    first = (msvc_project / "obj" / "b.obj").read_bytes()
    (msvc_project / "obj" / "b.obj").unlink()
    msvc_farm.run(cmd, cwd=msvc_project, **env)
    assert (msvc_project / "obj" / "b.obj").read_bytes() == first
    # Hits are reported to corefarmd asynchronously.
    wait_for(lambda: len(msvc_farm.daemon.lines("cached")) == 2, "two cache hits logged")
    assert len(msvc_farm.daemon.jobs("compile")) == 2, "no job ran twice"


def test_binary_installed_as_compiler(msvc_farm, msvc_project, toolbin, tmp_path):
    """MSBuild's CLToolPath: a copy of corefarm named like the compiler."""
    shim = tmp_path / "shim"
    shim.mkdir()
    shutil.copy(msvc_farm.wrapper(), shim / ("clang-cl" + EXE))
    msvc_farm.run([str(shim / "clang-cl"), "/nologo", "/c", "/Iinc", "/Foobj/", "a.c"], cwd=msvc_project,
                  **env_with(toolbin, PATH=f"{shim}{os.pathsep}{toolbin}{os.pathsep}{os.environ['PATH']}"))
    assert_objects(msvc_project, ["a.obj"])
    assert len(msvc_farm.daemon.jobs("compile")) == 1, msvc_farm.logs()
