"""`corefarm tasks` (task files) and the `[daemon] remote_tools` allow list."""

import json
import subprocess

import pytest

from conftest import IS_LINUX, wait_for

# Tools from system directories only, so sandboxed jobs don't touch
# unexported directories while searching PATH.
SYSTEM_PATH = "/usr/local/bin:/usr/bin:/bin"


def write_tasks(path, body):
    path.write_text(f'env = {{ PATH = "{SYSTEM_PATH}" }}\n' + body)
    return path


def task(id, script, after=(), remote=None, cwd=None):
    # JSON strings are valid TOML basic strings.
    lines = ["[[task]]", f"id = {json.dumps(id)}", f"command = {json.dumps(['sh', '-c', script])}"]
    if after:
        lines.append(f"after = {json.dumps(list(after))}")
    if remote is not None:
        lines.append(f"remote = {'true' if remote else 'false'}")
    if cwd:
        lines.append(f"cwd = {json.dumps(cwd)}")
    return "\n".join(lines) + "\n"


def run_tasks(farm, file, *args, check=True):
    return farm.run([farm.wrapper(), "tasks", str(file), *args], cwd=file.parent, check=check)


@pytest.fixture
def local_farm(farm):
    farm.start(local_slots=4)
    return farm


def test_dependency_order(local_farm, tmp_path):
    f = write_tasks(tmp_path / "tasks.toml",
                    task("link", "echo link >> log", after=["a", "b"])
                    + task("a", "sleep 0.2; echo a >> log")
                    + task("b", "echo b >> log")
                    + task("package", "echo package >> log", after=["link"]))
    r = run_tasks(local_farm, f, "-j", "4")
    order = (tmp_path / "log").read_text().split()
    assert sorted(order[:2]) == ["a", "b"]
    assert order[2:] == ["link", "package"]
    assert "4 succeeded, 0 failed, 0 not run" in r.stdout
    # Each task went through corefarmd under its id.
    assert len(local_farm.daemon.lines("local")) == (4 if IS_LINUX else 0), local_farm.logs()
    if IS_LINUX:
        assert any(l.startswith("[corefarmd] local link ") for l in local_farm.daemon.lines("local"))


def test_failure_stops_the_run(local_farm, tmp_path):
    f = write_tasks(tmp_path / "tasks.toml",
                    task("bad", "echo broken >&2; exit 3")
                    + task("after-bad", "touch after-bad", after=["bad"])
                    + task("independent", "touch independent"))
    r = run_tasks(local_farm, f, "-j1", check=False)
    assert r.returncode == 1
    assert "FAILED  bad (exit 3" in r.stdout
    assert "broken" in r.stderr
    assert "0 succeeded, 1 failed, 2 not run" in r.stdout
    assert not (tmp_path / "after-bad").exists()
    assert not (tmp_path / "independent").exists()


def test_keep_going_runs_independent_tasks(local_farm, tmp_path):
    f = write_tasks(tmp_path / "tasks.toml",
                    task("bad", "exit 1")
                    + task("after-bad", "touch after-bad", after=["bad"])
                    + task("independent", "touch independent"))
    r = run_tasks(local_farm, f, "-j1", "--keep-going", check=False)
    assert r.returncode == 1
    assert "1 succeeded, 1 failed, 1 not run" in r.stdout
    assert "not run: after-bad" in r.stdout
    assert (tmp_path / "independent").exists()
    assert not (tmp_path / "after-bad").exists()


def test_invalid_files(local_farm, tmp_path):
    f = write_tasks(tmp_path / "tasks.toml", task("a", "true", after=["b"]) + task("b", "true", after=["a"]))
    r = run_tasks(local_farm, f, check=False)
    assert r.returncode == 2
    assert "dependency cycle: a -> b -> a" in r.stderr
    f.write_text('[[task]]\nid = "a"\ncommand = ["true"]\ncomand = 1\n')
    assert run_tasks(local_farm, f, check=False).returncode == 2


def test_tasks_work_without_corefarmd(farm, tmp_path):
    farm.start(local_slots=1)
    farm.daemon.stop()
    f = write_tasks(tmp_path / "tasks.toml", task("a", "echo hi > out"))
    r = run_tasks(farm, f)
    assert (tmp_path / "out").read_text() == "hi\n"
    assert "1 succeeded" in r.stdout


@pytest.fixture
def exec_farm(farm, needs_sandbox):
    farm.helper()
    farm.start()
    return farm


def test_remote_tasks_run_on_a_helper(exec_farm, project):
    (project / "in.txt").write_text("hello\n")
    f = write_tasks(project / "tasks.toml",
                    task("upper", "tr a-z A-Z < in.txt > out/upper.txt", after=["mkdir"])
                    + task("mkdir", "mkdir -p out", remote=False)
                    + task("count", "wc -c < out/upper.txt > out/count.txt", after=["upper"]))
    r = run_tasks(exec_farm, f)
    assert "3 succeeded" in r.stdout, r.stdout + r.stderr
    assert (project / "out" / "upper.txt").read_text() == "HELLO\n"
    assert (project / "out" / "count.txt").read_text().strip() == "6"
    exec_jobs = exec_farm.daemon.jobs("exec")
    assert len(exec_jobs) == 2, exec_farm.logs()
    assert any(" exec upper " in l for l in exec_jobs)
    # remote = false never reaches corefarmd.
    assert not any("mkdir" in l for l in exec_farm.daemon.text().splitlines())


def test_remote_tools_allow_list(exec_farm, project, tmp_path):
    tools = project / "tools"
    tools.mkdir()
    (tools / "upper").write_text('#!/bin/sh\ntr a-z A-Z < "$1" > "$2"\n')
    (tools / "upper").chmod(0o755)
    (project / "in.txt").write_text("abc\n")
    cmd = [exec_farm.wrapper(), "run", "--", "sh", "-c", "upper in.txt out.txt < /dev/null"]
    path = f"{tools}:{SYSTEM_PATH}"

    # Not listed: intercepted builds run it locally.
    exec_farm.run(cmd, cwd=project, PATH=path, COREFARM_CONFIG=str(tmp_path / "none.toml"))
    assert (project / "out.txt").read_text() == "ABC\n"
    assert not exec_farm.daemon.jobs("exec")

    config = tmp_path / "config.toml"
    config.write_text('[daemon]\nremote_tools = ["upper"]\n')
    (project / "out.txt").unlink()
    exec_farm.run(cmd, cwd=project, PATH=path, COREFARM_CONFIG=str(config))
    assert (project / "out.txt").read_text() == "ABC\n"
    assert len(exec_farm.daemon.jobs("exec")) == 1, exec_farm.logs()

    # Remote jobs get no stdin, so a listed tool reading a pipe stays local.
    piped = [exec_farm.wrapper(), "run", "--", "sh", "-c", "echo x | upper in.txt out2.txt"]
    exec_farm.run(piped, cwd=project, PATH=path, COREFARM_CONFIG=str(config))
    assert (project / "out2.txt").read_text() == "ABC\n"
    assert len(exec_farm.daemon.jobs("exec")) == 1, exec_farm.logs()


def test_excluded_script_with_the_name_of_the_tool(exec_farm, project):
    """The script stays local, the tool it calls goes to a helper."""
    for name, text in {
        "tools/upper": '#!/bin/sh\ntr a-z A-Z < "$1" > "$2"\n',
        "scripts/upper": f'#!/bin/sh\necho "$0" >> log\nexec {project}/tools/upper "$@" < /dev/null\n',
    }.items():
        f = project / name
        f.parent.mkdir()
        f.write_text(text)
        f.chmod(0o755)
    (project / "in.txt").write_text("abc\n")
    config = project / "corefarm.toml"
    script = project / "scripts" / "upper"

    def build(settings):
        config.write_text(f"[daemon]\n{settings}\n")
        for f in ("out.txt", "log"):
            (project / f).unlink(missing_ok=True)
        before = len(exec_farm.daemon.jobs("exec"))
        exec_farm.run([exec_farm.wrapper(), "run", "--", "sh", "-c", "upper in.txt out.txt < /dev/null"], cwd=project,
                      PATH=f"{script.parent}:{SYSTEM_PATH}", COREFARM_CONFIG=str(config))
        assert (project / "out.txt").read_text() == "ABC\n"
        assert (project / "log").read_text() == f"{script}\n"
        return exec_farm.daemon.jobs("exec")[before:]

    for settings in (
        'remote_tools = ["upper"]\nexclude = ["$COREFARM_CONFIG_DIR/scripts/*"]',
        # The script only has the same name.
        'remote_tools = ["$COREFARM_CONFIG_DIR/tools/upper"]',
    ):
        assert len(build(settings)) == 1, exec_farm.logs()
    assert not build('remote_tools = ["upper"]\nexclude = ["upper"]')


def test_remote_tests_run_only_once(exec_farm, project):
    config = project / "corefarm.toml"
    config.write_text('[daemon]\nremote_tests = [["sh", "check.sh"]]\n')
    script = 'echo x >> runs\necho "result $1"\nsleep "$2"\nexit "$1"\n'
    for name in ("check.sh", "other.sh"):
        (project / name).write_text(script)
    env = {"PATH": SYSTEM_PATH, "COREFARM_CONFIG": str(config)}

    def run(command):
        (project / "runs").unlink(missing_ok=True)
        before = len(exec_farm.daemon.jobs("exec"))
        r = exec_farm.run([exec_farm.wrapper(), "run", "--", "env", *command.split()], cwd=project, check=False, **env)
        assert f"result {r.returncode}" in r.stdout, r.stderr
        assert (project / "runs").read_text() == "x\n", exec_farm.logs()
        return r.returncode, len(exec_farm.daemon.jobs("exec")) - before

    assert run("sh check.sh 0 0") == (0, 1), exec_farm.logs()
    assert run("sh check.sh 3 0") == (3, 1), "a failed test stays failed"
    assert run("sh other.sh 3 0") == (3, 0), "not a test"
    assert not exec_farm.daemon.lines("fallback"), exec_farm.logs()

    # Stopped by the test tool: it also ends on the helper.
    p = subprocess.Popen([exec_farm.wrapper(), "sh", "check.sh", "0", "300"], cwd=project, env=exec_farm.env(**env),
                         stdin=subprocess.DEVNULL)
    wait_for(lambda: running("sleep 300"), "the test to start")
    p.kill()
    p.wait()
    wait_for(lambda: exec_farm.daemon.lines("stopped"), "corefarmd to notice")
    wait_for(lambda: not running("sleep 300"), "the test to end on the helper")


def running(command):
    return subprocess.run(["pgrep", "-fx", command], capture_output=True).returncode == 0
