corefarm
========

The client. It has two forms: a **wrapper** around one program, and ``run``,
which intercepts programs in a whole build.

Wrapper
-------

.. code-block:: text

   corefarm <program> [args...]

Runs ``<program>`` through ``corefarmd``: on a free local slot, on a helper,
or locally as a fallback. The exit code, stdout and stderr are those of the
program.

.. code-block:: console

   $ corefarm gcc -O2 -c src/main.c -o build/main.o
   $ make -j40 CC="corefarm gcc" CXX="corefarm g++"
   $ cmake -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm ..

What can be distributed:

* compiles (``-c`` or ``-S``) with gcc, clang and their versioned or
  cross-prefixed names (``gcc-13``, ``x86_64-linux-gnu-gcc``, ``clang++-18``),
* programs listed in :envvar:`COREFARM_EXEC` (exec mode only).

Everything else, such as linking, runs locally without asking the daemon.
If ``corefarmd`` isn't running, everything runs locally.

``run`` (Linux)
---------------

.. program:: corefarm run

.. code-block:: text

   corefarm run [--intercept PROG,...] [--exec PROG,...] -- <command> [args...]

Runs ``<command>`` with a small interception library preloaded
(``LD_PRELOAD``). Whenever any process in the build's process tree starts one
of the intercepted programs, it starts ``corefarm <program> ...`` instead.
This works with every build system, compilers called from scripts, and
nested builds, without touching build files.

The library is embedded in the ``corefarm`` binary and extracted to
``~/.cache/corefarm/`` on first use.

.. option:: --intercept PROG,...

   Programs to route through corefarm, by name (comma separated). Replaces
   the default list: ``cc``, ``c++``, ``gcc``, ``g++``, ``clang``,
   ``clang++``, and versioned variants such as ``gcc-13`` or ``clang-18``
   found in ``PATH``.

.. option:: --exec PROG,...

   Non-compiler programs that may run remotely in the sandbox (exec mode).
   They are intercepted too. Only list deterministic tools that read files
   and write files inside the project, and do nothing else: code generators,
   compilers for other languages, asset converters. See
   :doc:`../examples/code-generators`.

Examples:

.. code-block:: console

   $ corefarm run -- make -j64
   $ corefarm run -- ninja -C build -j64
   $ corefarm run -- ./build.sh
   $ corefarm run --intercept g++,clang++ -- make -j64        # only C++ compiles
   $ corefarm run --exec protoc,flatc -- make -j64            # plus code generators

Limits:

* Statically linked build tools (rare) bypass ``LD_PRELOAD``. Use the wrapper
  for those.
* Interception happens inside the build tool's processes. Programs started
  with a cleared environment (``env -i``) are not intercepted.

Options
-------

.. program:: corefarm

.. option:: -h, --help

   Show usage.

.. option:: --version

   Show the version.

Environment
-----------

See :doc:`environment`. The important ones:

* :envvar:`COREFARM_SOCKET`: where ``corefarmd`` listens,
* :envvar:`COREFARM_VERBOSE`: explain why jobs run locally,
* :envvar:`COREFARM_EXEC`, :envvar:`COREFARM_NO_EXEC`: control exec mode.
