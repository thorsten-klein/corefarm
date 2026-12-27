#!/usr/bin/env python3
"""Portable smoke test for corefarm (Linux, macOS, Windows).

Starts one corefarm-helper and an corefarmd with no local slots on this machine, then
compiles through corefarm and checks that:
  - a good file compiles remotely and produces an object file
  - a broken file fails with its own file name in the error message

usage: tests/smoke.py --bin target/release [--cc clang]
"""

import argparse
import os
import pathlib
import re
import socket
import subprocess
import sys
import tempfile
import time

EXE = ".exe" if os.name == "nt" else ""


def wait_for(cond, what, timeout=10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = cond()
        if value:
            return value
        time.sleep(0.1)
    raise SystemExit(f"FAIL: timed out waiting for {what}")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="directory with corefarmd, corefarm-helper, corefarm")
    ap.add_argument("--cc", default="clang", help="compiler to test with")
    args = ap.parse_args()
    binary = lambda name: str(pathlib.Path(args.bin, name + EXE).resolve())

    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        work = pathlib.Path(tmp)
        (work / "inc").mkdir()
        (work / "inc" / "answer.h").write_text("#define ANSWER 42\n")
        (work / "a.c").write_text('#include "answer.h"\nint answer(void) { return ANSWER + OFFSET; }\n')
        (work / "bad.c").write_text("int ok;\nint broken = ;\n")

        helper_log = work / "helper.log"
        corefarmd_log = work / "corefarmd.log"
        procs = []
        try:
            with open(helper_log, "w") as log:
                procs.append(subprocess.Popen(
                    [binary("corefarm-helper"), "--listen", "127.0.0.1:0", "--slots", "2", "--workdir", str(work / "h")],
                    stderr=log,
                ))
            addr = wait_for(
                lambda: (m := re.search(r"listening on (\S+)", helper_log.read_text())) and m.group(1),
                "helper to listen",
                # The helper probes every GCC on PATH before it listens; Windows
                # runners have several (MinGW, Strawberry Perl, ...).
                timeout=60.0,
            )

            endpoint = f"127.0.0.1:{free_port()}" if os.name == "nt" else str(work / "corefarmd.sock")
            env = dict(os.environ, COREFARM_SOCKET=endpoint, COREFARM_VERBOSE="1")
            with open(corefarmd_log, "w") as log:
                procs.append(subprocess.Popen(
                    [binary("corefarmd"), "--socket", endpoint, "--local-slots", "0", "--helper", f"{addr}=2"],
                    stderr=log,
                    env=env,
                ))
            wait_for(lambda: "listening on" in corefarmd_log.read_text(), "corefarmd to listen")

            stub = [binary("corefarm"), args.cc]
            good = subprocess.run(stub + ["-Iinc", "-DOFFSET=0", "-O2", "-c", "a.c", "-o", "a.o"],
                                  cwd=work, env=env, capture_output=True, text=True)
            if good.returncode != 0:
                raise SystemExit(f"FAIL: good compile exited {good.returncode}:\n{good.stderr}")
            obj = work / "a.o"
            if not obj.is_file() or obj.stat().st_size == 0:
                raise SystemExit("FAIL: a.o missing or empty")
            if "] remote " not in corefarmd_log.read_text():
                raise SystemExit("FAIL: a.c was not compiled remotely")
            print(f"ok: a.c compiled remotely ({obj.stat().st_size} bytes)")

            bad = subprocess.run(stub + ["-c", "bad.c", "-o", "bad.o"],
                                 cwd=work, env=env, capture_output=True, text=True)
            if bad.returncode == 0:
                raise SystemExit("FAIL: broken file compiled with exit 0")
            if "bad.c" not in bad.stderr:
                raise SystemExit(f"FAIL: error lacks file name:\n{bad.stderr}")
            print(f"ok: compile error reported for bad.c, exit {bad.returncode}")
            print("smoke test passed")
        except BaseException:
            for log in (helper_log, corefarmd_log):
                if log.exists():
                    print(f"--- {log.name}\n{log.read_text()}", file=sys.stderr)
            raise
        finally:
            for p in procs:
                p.terminate()
            for p in procs:
                p.wait(timeout=10)


if __name__ == "__main__":
    main()
