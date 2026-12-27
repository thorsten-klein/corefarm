corefarm
========

The client. It has two forms: a **wrapper** around one program, and ``run``,
which intercepts programs in a whole build. ``corefarm cache`` inspects the
result cache.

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

With the :doc:`result cache <../cache>` enabled, compiles are looked up in
the cache first; a hit writes the stored object file and doesn't ask the
daemon for a slot.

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

When the command ends, ``run`` prints a short summary on stderr:

.. code-block:: text

   [corefarm] build finished in 41.3 s: 812 jobs (640 remote, 120 local, 40 cached, 12 fallback), cache hits 5 %; 37 other commands ran locally
   [corefarm] top fallback reasons: 9x job used /opt/sdk/include/x.h, which is not exported (add --export to allow it); 3x 10.0.0.12:7700: connection refused

* *remote*: ran on a helper; *local*: ran on one of ``corefarmd``'s local
  slots; *cached*: answered by the :doc:`result cache <../cache>`;
  *fallback*: tried the farm, then ran locally (the reason is shown; also
  when ``corefarmd`` isn't running).
* *other commands*: intercepted programs that can't be distributed, such as
  link steps and compiler probes. They don't count as jobs.
* The cache hit rate is cached jobs divided by all jobs.

Every wrapper started by the build appends one line to a temporary file
that ``run`` reads at the end, so the summary covers exactly this build,
even when several builds share one daemon or the daemon isn't running. Set
:envvar:`COREFARM_SUMMARY` to ``0`` to turn it off.

Limits:

* Statically linked build tools (rare) bypass ``LD_PRELOAD``. Use the wrapper
  for those.
* Interception happens inside the build tool's processes. Programs started
  with a cleared environment (``env -i``) are not intercepted.

``cache``
---------

.. code-block:: text

   corefarm cache [stats|clear]

Shows (``stats``, the default) or empties (``clear``) the
:doc:`result cache <../cache>`:

.. code-block:: console

   $ corefarm cache stats
   directory: /home/me/.cache/corefarm/results
   enabled:   yes
   entries:   1834
   size:      412.7 MiB of 5120 MiB
   $ corefarm cache clear
   cleared /home/me/.cache/corefarm/results

Both work while the cache is switched off, on the directory it would use.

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
* :envvar:`COREFARM_EXEC`, :envvar:`COREFARM_NO_EXEC`: control exec mode,
* :envvar:`COREFARM_CACHE`, :envvar:`COREFARM_CACHE_DIR`,
  :envvar:`COREFARM_CACHE_SIZE`: the result cache.

``corefarm`` reads the ``[cache]`` section and ``[daemon] socket`` of the
:doc:`configuration file <config-file>`, and ignores the file if it is
broken, so it never breaks a build. If ``corefarmd`` runs with a
``--socket`` option instead, set :envvar:`COREFARM_SOCKET` for your builds.
