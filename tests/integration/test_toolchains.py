"""Compile mode with prefixed cross-GCC toolchains: helpers offer registered
toolchains, jobs only go to helpers with the same compiler release, specs
files of the toolchain work, and response-file compiles are distributed.

The "toolchains" are wrapper scripts around the host gcc that report their
own target, version and vendor banner, so no cross compiler is needed.
"""

import os
import pathlib
import shutil
import stat

import pytest

FAKE_GCC = r"""#!/bin/sh
here=$(cd "$(dirname "$0")/.." && pwd)
for a in "$@"; do
  case "$a" in
    --version) echo "$(basename "$0") (Fake SDK @REL@) 12.2.0"; exit 0;;
    -dumpmachine) echo arm-none-eabi; exit 0;;
    -dumpfullversion|-dumpversion) echo 12.2.0; exit 0;;
    -print-file-name=*)
      n=${a#-print-file-name=}
      if [ -f "$here/lib/$n" ]; then echo "$here/lib/$n"; else echo "$n"; fi
      exit 0;;
  esac
done
# Like a real cross toolchain: bare specs names are found in its lib dir.
n=$#
for a in "$@"; do
  case "$a" in
    -specs=*|--specs=*)
      v=${a#*specs=}
      case "$v" in */*) ;; *) [ -f "$here/lib/$v" ] && a="-specs=$here/lib/$v";; esac;;
  esac
  set -- "$@" "$a"
done
shift $n
exec gcc "$@"
"""

# Defines FAKE_NANO while preprocessing, as a stand-in for newlib-nano's specs.
NANO_SPECS = """%rename cpp_unique_options fake_nano_cpp_unique_options

*cpp_unique_options:
-DFAKE_NANO=1 %(fake_nano_cpp_unique_options)

"""


def make_toolchain(root: pathlib.Path, release: str) -> pathlib.Path:
    """A fake SDK under root: bin/arm-none-eabi-gcc and lib/nano.specs."""
    (root / "bin").mkdir(parents=True)
    (root / "lib").mkdir()
    gcc = root / "bin" / "arm-none-eabi-gcc"
    gcc.write_text(FAKE_GCC.replace("@REL@", release))
    gcc.chmod(gcc.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    (root / "lib" / "nano.specs").write_text(NANO_SPECS)
    return gcc


@pytest.fixture
def needs_posix_gcc():
    if os.name == "nt" or not shutil.which("gcc"):
        pytest.skip("needs a POSIX shell and gcc")


@pytest.fixture
def src(tmp_path) -> pathlib.Path:
    d = tmp_path / "proj"
    d.mkdir()
    (d / ".git").mkdir()
    (d / "a.c").write_text("int answer(void) { return 42; }\n")
    return d


def env(tmp_path, **extra):
    # Compile mode only, and a private toolchain identity cache.
    return dict(COREFARM_NO_EXEC="1", XDG_CACHE_HOME=str(tmp_path / "cache"), **extra)


def start(farm, tmp_path, helper_release):
    initiator_gcc = make_toolchain(tmp_path / "sdk-initiator", "1.0")
    helper_gcc = make_toolchain(tmp_path / "sdk-helper", helper_release)
    h = farm.helper(sandbox=False, extra=["--toolchain", str(helper_gcc)])
    farm.start(local_slots=0)
    return initiator_gcc, h


def test_matching_toolchain_compiles_remotely(farm, tmp_path, src, needs_posix_gcc):
    gcc, h = start(farm, tmp_path, "1.0")
    assert "GCC toolchain: arm-none-eabi-gcc 12.2.0 for arm-none-eabi" in h.text()
    farm.run([farm.wrapper(), str(gcc), "-O2", "-c", "a.c", "-o", "a.o"], cwd=src, **env(tmp_path))
    assert (src / "a.o").stat().st_size > 0
    jobs = farm.daemon.jobs("compile")
    assert len(jobs) == 1, farm.logs()
    assert "a.c" in jobs[0]
    assert "rejected" not in h.text()


def test_other_release_runs_locally_with_reason(farm, tmp_path, src, needs_posix_gcc):
    gcc, _ = start(farm, tmp_path, "1.1")
    summary = tmp_path / "summary.tsv"
    summary.write_text("")
    r = farm.run([farm.wrapper(), str(gcc), "-c", "a.c", "-o", "a.o"], cwd=src,
                 **env(tmp_path, COREFARM_SUMMARY_FILE=str(summary)))
    assert (src / "a.o").stat().st_size > 0
    assert not farm.daemon.jobs("compile")
    reason = "no helper has arm-none-eabi-gcc 12.2.0 for arm-none-eabi"
    assert reason in r.stderr
    assert any(reason in line for line in farm.daemon.lines("local")), farm.logs()
    assert summary.read_text().startswith("fallback\t" + reason)


def test_specs_of_the_toolchain_work_remotely(farm, tmp_path, src, needs_posix_gcc):
    gcc, h = start(farm, tmp_path, "1.0")
    (src / "a.c").write_text("#ifndef FAKE_NANO\n#error specs not applied\n#endif\nint f(void) { return 1; }\n")
    farm.run([farm.wrapper(), str(gcc), "--specs=nano.specs", "-c", "a.c", "-o", "a.o"], cwd=src,
             **env(tmp_path))
    assert len(farm.daemon.jobs("compile")) == 1, farm.logs()
    assert "rejected" not in h.text()


def test_specs_from_the_project_stay_local(farm, tmp_path, src, needs_posix_gcc):
    gcc, _ = start(farm, tmp_path, "1.0")
    (src / "my.specs").write_text(NANO_SPECS)
    r = farm.run([farm.wrapper(), str(gcc), "-specs=./my.specs", "-c", "a.c", "-o", "a.o"], cwd=src,
                 **env(tmp_path))
    assert not farm.daemon.jobs("compile")
    assert "specs file ./my.specs is not part of the toolchain" in r.stderr


def test_response_file_compile_goes_remote(farm, tmp_path, src, needs_posix_gcc):
    gcc, _ = start(farm, tmp_path, "1.0")
    (src / "a.c").write_text('const char *g(void) { return GREETING; }\n')
    (src / "inc.rsp").write_text('-DGREETING="\\"hi there\\""\n')
    (src / "a.rsp").write_text("-O2 @inc.rsp\n-c a.c -o 'out dir/a.o'\n")
    (src / "out dir").mkdir()
    farm.run([farm.wrapper(), str(gcc), "@a.rsp"], cwd=src, **env(tmp_path))
    assert (src / "out dir" / "a.o").stat().st_size > 0
    jobs = farm.daemon.jobs("compile")
    assert len(jobs) == 1, farm.logs()
    assert "a.c" in jobs[0]
