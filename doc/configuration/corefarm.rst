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
* compiles (``/c``) with MSVC's ``cl`` and LLVM's ``clang-cl``, one job per
  source file (see :ref:`msvc-drivers`),
* programs listed in :envvar:`COREFARM_EXEC` (exec mode only).

Everything else, such as linking, runs locally without asking the daemon.
If ``corefarmd`` isn't running, everything runs locally.

With the :doc:`result cache <../cache>` enabled, compiles are looked up in
the cache first; a hit writes the stored object file and doesn't ask the
daemon for a slot.

.. _msvc-drivers:

MSVC drivers
------------

.. code-block:: text

   corefarm cl [cl options...]
   corefarm clang-cl [cl options...]

When ``<program>`` is ``cl``, ``cl.exe`` or ``clang-cl`` (any path, any
case), ``corefarm`` reads the command line the way ``cl.exe`` does,
including response files (``@file``). An invocation with ``/c`` and several
sources becomes one job per source, run in parallel like ``/MP`` (up to
:envvar:`COREFARM_MSVC_JOBS` at once). Each job preprocesses locally with
your compiler and options, then compiles on a helper that has ``clang-cl``
or exactly your ``cl.exe``. Debug info is compiled with ``/Z7`` instead of
``/Zi``. Invocations that can't be distributed run unchanged. See
:doc:`../examples/visual-studio` for the details and for MSBuild and CMake.

Installed as the compiler
   When the ``corefarm`` binary is started under the name ``cl.exe`` or
   ``clang-cl.exe`` (a copy or hard link, for MSBuild's ``CLToolPath``), it
   behaves like ``corefarm cl``. It runs the real compiler from
   :envvar:`COREFARM_CL` (:envvar:`COREFARM_CLANG_CL`), or else the first
   file of that name in ``PATH`` that isn't itself.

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
  :envvar:`COREFARM_CACHE_SIZE`: the result cache,
* :envvar:`COREFARM_MSVC_CLANG_CL`, :envvar:`COREFARM_MSVC_PCH`,
  :envvar:`COREFARM_MSVC_ZI`, :envvar:`COREFARM_MSVC_JOBS`,
  :envvar:`COREFARM_CL`, :envvar:`COREFARM_CLANG_CL`: MSVC compiles.

``corefarm`` reads the ``[cache]`` section and ``[daemon] socket`` of the
:doc:`configuration file <config-file>`, and ignores the file if it is
broken, so it never breaks a build. If ``corefarmd`` runs with a
``--socket`` option instead, set :envvar:`COREFARM_SOCKET` for your builds.
