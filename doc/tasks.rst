Task files
==========

Not everything worth distributing is a compile driven by a build system.
Shader compilation, asset conversion, test suites split into shards, and
batches of code generators are often scripted loops. ``corefarm tasks``
runs such work from a small TOML file: it starts tasks in parallel as soon
as the tasks they depend on are done, and sends each one through
``corefarmd`` like an intercepted command, so it runs on a helper when one
is free and on your machine otherwise.

.. code-block:: console

   $ /opt/corefarm/corefarm tasks shaders.toml -j 64
   [1/3] ok      blur.frag (0.4s)
   [2/3] ok      tonemap.frag (0.4s)
   [3/3] ok      pack (0.1s)
   corefarm tasks: 3 succeeded, 0 failed, 0 not run (0.6s)

The task file
-------------

.. code-block:: toml

   # Optional defaults for every task.
   env = { LC_ALL = "C" }
   # cwd = "build"            # relative to this file; default: this file's directory
   # remote = true

   [[task]]
   id = "blur.frag"
   command = ["glslc", "-O", "src/blur.frag", "-o", "out/blur.spv"]

   [[task]]
   id = "tonemap.frag"
   command = ["glslc", "-O", "src/tonemap.frag", "-o", "out/tonemap.spv"]

   [[task]]
   id = "pack"
   command = ["python3", "tools/pack.py", "out/", "-o", "shaders.pak"]
   after = ["blur.frag", "tonemap.frag"]
   remote = false

Each ``[[task]]`` has:

.. list-table::
   :header-rows: 1
   :widths: 15 20 65

   * - Key
     - Type
     - Meaning
   * - ``id``
     - string, required
     - Unique name, shown in the status lines, the ``corefarmd`` log and the
       coordinator's build monitor.
   * - ``command``
     - list of strings, required
     - Program and arguments, run directly (no shell). Use
       ``["sh", "-c", "..."]`` for redirections and pipes. A program with a
       ``/`` is relative to ``cwd``; other names are looked up in ``PATH``.
   * - ``cwd``
     - path
     - Working directory, relative to the file-level ``cwd`` (which is
       relative to the task file). Default: the file-level ``cwd``.
   * - ``env``
     - table
     - Variables set on top of the inherited environment and the file-level
       ``env``.
   * - ``after``
     - list of ids
     - Tasks that must succeed before this one starts.
   * - ``remote``
     - boolean
     - Whether the task may run on a helper. Default: the file-level
       ``remote``, else ``true``.

Unknown keys, duplicate ids, unknown ids in ``after`` and dependency cycles
are errors; nothing runs then:

.. code-block:: console

   $ /opt/corefarm/corefarm tasks broken.toml
   corefarm tasks: broken.toml: dependency cycle: link -> compile -> link

Where tasks run
---------------

A task with ``remote = true`` is started through the ``corefarm`` wrapper,
with its program allowed for exec mode exactly as ``corefarm run --exec``
would allow it. ``corefarmd`` then decides, as for every job: a local slot
if one is free, else a helper with a sandbox (Linux), else it waits for a
slot. Anything that can't run remotely falls back to running locally:
no ``corefarmd``, macOS or Windows initiators, a task reading files outside
the exported directories (see :doc:`concepts`), a helper failing. A task
whose program is a compiler is handled like any compile (compile or exec
mode, :doc:`result cache <cache>`).

The same rules as for ``--exec`` apply. A remote task:

* sees your machine's files read-only, except the project directory, and
  only those that ``corefarmd`` exports,
* gets its file changes applied on your machine when it ends. Changes
  outside the project make it run again locally; ``/tmp`` is private
  scratch space of the job and is thrown away,
* gets no stdin (tasks always run with stdin from ``/dev/null``),
* should not depend on the network, the time of day, or other processes on
  your machine.

Set ``remote = false`` for tasks that need your machine: anything talking
to devices, services or the network, writing outside the project, or
starting long-lived processes. Those run directly, without ``corefarmd``,
still within the ``-j`` limit.

Options
-------

.. program:: corefarm tasks

.. code-block:: text

   corefarm tasks FILE [-j N] [--keep-going]

.. option:: -j N, --jobs N

   Tasks running at the same time. Default: the number of CPUs. With
   helpers, use more: tasks waiting for a slot cost almost nothing, and
   ``corefarmd`` hands out slots as they become free.

.. option:: -k, --keep-going

   After a failure, still run the tasks that don't depend on the failed
   one. Without it, no new task starts after the first failure; running
   tasks finish.

Each task's stdout and stderr are collected and printed after its status
line when it ends, so the output of parallel tasks doesn't interleave.
Tasks that didn't run are listed at the end.

The exit status is 0 when every task succeeded, 1 when a task failed or
didn't run, and 2 when the task file is invalid.

Example: shader compilation
---------------------------

Generate the task file from the sources, for example in a build step:

.. code-block:: python

   # gen_shader_tasks.py: one task per shader
   import json
   import pathlib

   lines = ['cwd = ".."']  # the task file lives in build/
   for src in sorted(pathlib.Path("shaders").iterdir()):
       if src.suffix in (".vert", ".frag", ".comp"):
           command = ["glslc", "-O", str(src), "-o", f"build/shaders/{src.name}.spv"]
           # JSON strings and lists are valid TOML.
           lines += ["[[task]]", f"id = {json.dumps(src.name)}", f"command = {json.dumps(command)}"]
   pathlib.Path("build/shaders.toml").write_text("\n".join(lines) + "\n")

.. code-block:: console

   $ mkdir -p build/shaders && python3 gen_shader_tasks.py
   $ /opt/corefarm/corefarm tasks build/shaders.toml -j 128

``glslc`` reads only the shader and its includes from the project and
writes one file, which makes it a good remote task. On the helper it runs
your machine's ``glslc``, so no SDK needs to be installed there.

Example: test sharding
----------------------

Test suites are a natural fit: one long run becomes many independent
shards. Make sure the tests are hermetic enough for a sandbox (no network,
no fixed ports, temporary files only in ``/tmp``), or run them with
``remote = false`` to use only your own cores.

A test that fails on a helper runs again on your machine. To avoid that, add its command to
:ref:`remote_tests <remote-tests>`.

GoogleTest splits a test binary into shards with two environment variables:

.. code-block:: toml

   cwd = "build"
   env = { GTEST_TOTAL_SHARDS = "4" }

   [[task]]
   id = "unit-0"
   command = ["./unit_tests", "--gtest_brief=1"]
   env = { GTEST_SHARD_INDEX = "0" }

   [[task]]
   id = "unit-1"
   command = ["./unit_tests", "--gtest_brief=1"]
   env = { GTEST_SHARD_INDEX = "1" }

   [[task]]
   id = "unit-2"
   command = ["./unit_tests", "--gtest_brief=1"]
   env = { GTEST_SHARD_INDEX = "2" }

   [[task]]
   id = "unit-3"
   command = ["./unit_tests", "--gtest_brief=1"]
   env = { GTEST_SHARD_INDEX = "3" }

CTest selects every n-th test with ``-I start,end,stride``:

.. code-block:: toml

   [[task]]
   id = "ctest-1"
   command = ["ctest", "--test-dir", "build", "-I", "1,,4", "--output-on-failure"]

   [[task]]
   id = "ctest-2"
   command = ["ctest", "--test-dir", "build", "-I", "2,,4", "--output-on-failure"]

   [[task]]
   id = "ctest-3"
   command = ["ctest", "--test-dir", "build", "-I", "3,,4", "--output-on-failure"]

   [[task]]
   id = "ctest-4"
   command = ["ctest", "--test-dir", "build", "-I", "4,,4", "--output-on-failure"]

Combine both with a build task in front, so one command builds and tests:

.. code-block:: toml

   [[task]]
   id = "build"
   command = ["corefarm", "run", "--", "ninja", "-C", "build"]
   remote = false

   [[task]]
   id = "unit-0"
   command = ["./build/unit_tests"]
   env = { GTEST_TOTAL_SHARDS = "2", GTEST_SHARD_INDEX = "0" }
   after = ["build"]

   [[task]]
   id = "unit-1"
   command = ["./build/unit_tests"]
   env = { GTEST_TOTAL_SHARDS = "2", GTEST_SHARD_INDEX = "1" }
   after = ["build"]

``corefarm tasks --keep-going`` reports every failing shard instead of
stopping at the first one.

Tasks or ``corefarm run``?
--------------------------

If a build system already runs the commands, use ``corefarm run`` with
``--exec`` or ``[daemon] remote_tools`` (see :doc:`configuration/corefarm`):
nothing to write, and the build system keeps track of what is up to date.
Task files are for work without a build system, or where the build system
runs it serially.
