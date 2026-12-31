corefarm
========

The client. It has two forms: a **wrapper** around one program, and ``run``,
which intercepts programs in a whole build. ``corefarm init`` and ``corefarm
doctor`` set up and check the configuration (see :doc:`doctor`).
``corefarm tasks`` runs the commands of a task file, ``corefarm cache``
inspects the result cache, ``corefarm cache serve`` runs a shared cache
server, ``corefarm certs`` manages the farm's certificates, and ``corefarm
upgrade FILE`` installs a downloaded newer version (see :ref:`Upgrade <upgrade>`).

Wrapper
-------

.. code-block:: text

   corefarm <program> [args...]

Runs ``<program>`` through ``corefarmd``: on a free local slot, on a helper,
or locally as a fallback. The exit code, stdout and stderr are those of the
program.

.. code-block:: console

   $ /opt/corefarm/corefarm gcc -O2 -c src/main.c -o build/main.o
   $ make -j40 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"
   $ cmake -DCMAKE_C_COMPILER_LAUNCHER=/opt/corefarm/corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=/opt/corefarm/corefarm ..

What can be distributed:

* compiles (``-c`` or ``-S``) with gcc, clang and their versioned or
  cross-prefixed names (``gcc-13``, ``x86_64-linux-gnu-gcc``, ``clang++-18``),
* compiles (``/c``) with MSVC's ``cl`` and LLVM's ``clang-cl``, one job per
  source file (see :ref:`msvc-drivers`),
* programs listed in ``[daemon] remote_tools`` or :envvar:`COREFARM_EXEC`
  (exec mode only), unless their stdin is a pipe or a file: remote jobs get
  no stdin, so such invocations run locally.

Everything else, such as linking, runs locally without asking the daemon.
If ``corefarmd`` isn't running, the wrapper starts it in the background
(see :doc:`doctor`); if that is turned off or fails, everything runs locally.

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

   Programs to route through corefarm, by file name (comma separated).
   Replaces the default, ``@compilers``: every ``cc``, ``c++``, ``gcc``,
   ``g++``, ``clang`` and ``clang++``, also with a target prefix
   (``arm-none-eabi-gcc``, ``x86_64-linux-gnu-g++``) and/or a version suffix
   (``gcc-13``, ``clang-18``), wherever the program is installed, so cross
   compilers called by absolute path are covered without configuration.
   ``@compilers`` can be part of the list: ``--intercept @compilers,mycc``.

.. option:: --export DIR

   Let remote jobs of this build read ``DIR`` (repeatable). Adds to
   :envvar:`COREFARM_EXPORT`, which the wrappers send to ``corefarmd`` with
   each job; the daemon's own exports stay as they are.

.. option:: --exec PROG,...

   Non-compiler programs that may run remotely in the sandbox (exec mode).
   They are intercepted too. Only list deterministic tools that read files
   and write files inside the project, and do nothing else: code generators,
   compilers for other languages, asset converters. An entry with a ``/`` is a
   path. Adds to
   ``[daemon] remote_tools`` (see :ref:`remote-tools`). See
   :doc:`../examples/code-generators`.

Examples:

.. code-block:: console

   $ /opt/corefarm/corefarm run -- make -j64
   $ /opt/corefarm/corefarm run -- ninja -C build -j64
   $ /opt/corefarm/corefarm run -- ./build.sh
   $ /opt/corefarm/corefarm run --intercept g++,clang++ -- make -j64        # only C++ compiles
   $ /opt/corefarm/corefarm run --exec protoc,flatc -- make -j64            # plus code generators

**Parallelism.** When ``corefarmd`` has helpers, ``run`` sets
``MAKEFLAGS=-jN`` and ``CMAKE_BUILD_PARALLEL_LEVEL=N`` for the build, ``N``
being the daemon's local slots plus the slots of the helpers that are up,
unless they are already set. ``make`` and ``cmake --build`` follow them; a
``-j`` on the command line still wins. ``ninja`` has no such variable: pass
``-j N`` yourself.

When the command ends, ``run`` prints a short summary on stderr:

.. code-block:: text

   [corefarm] build finished in 41.3 s: 812 jobs (640 remote, 120 local, 40 cached, 12 fallback), cache hits 5 %; 37 other compiler calls ran locally (linking, preprocessing, compiler checks)
   [corefarm] top fallback reasons: 9x job used /data/sdk/include/x.h, which is not exported; add `exports = ["/data/sdk"]` to [daemon] in /home/me/.config/corefarm/config.toml and restart corefarmd, or build with `corefarm run --export /data/sdk`; 3x 10.0.0.12:7700: connection refused

* *remote*: ran on a helper; *local*: ran on one of ``corefarmd``'s local
  slots; *cached*: answered by the :doc:`result cache <../cache>`;
  *fallback*: tried the farm, then ran locally (the reason is shown; also
  when ``corefarmd`` isn't running).
* *other compiler calls*: intercepted programs that can't be distributed,
  such as link steps and compiler probes. They don't count as jobs.
* The cache hit rate is cached jobs divided by all jobs.
* ``hint:`` lines follow when the build didn't use the farm well: no
  compiler call was intercepted at all; never more jobs ran at once than
  ``corefarmd`` has local slots while helpers were available (with the
  ``-j`` to use instead); or compiler calls came from a ccache launcher,
  which preprocesses locally (corefarm's own :doc:`result cache
  <../cache>` replaces it).

Every wrapper started by the build appends one line to a temporary file
that ``run`` reads at the end, so the summary covers exactly this build,
even when several builds share one daemon or the daemon isn't running. Set
:envvar:`COREFARM_SUMMARY` to ``0`` to turn it off.

.. _remote-tools:

Remote tools (allow list)
~~~~~~~~~~~~~~~~~~~~~~~~~

Compilers are always routed. Every other program runs locally unless it is
on the allow list: ``[daemon] remote_tools`` in the :doc:`configuration file
<config-file>`, plus ``--exec`` and :envvar:`COREFARM_EXEC`. A team can keep
the list in ``/etc/corefarm/config.toml`` once, instead of on every command
line:

.. code-block:: toml

   [daemon]
   remote_tools = ["protoc", "flatc", "glslc", "glslangValidator"]

An entry is one of these:

* a file name such as ``protoc``: every program with this name, wherever it is,
* a path such as ``/usr/bin/protoc``: only this program. ``*`` stands for any text
  in the directory: ``*/sdk/bin/protoc``. For ``~``, ``$VAR`` and the directory of
  the configuration file, see :ref:`config-paths`.

Paths are compared as the program is called; symlinks aren't followed.

``corefarm run`` intercepts the listed programs and sends them to ``corefarmd``, which runs them on a helper with
a sandbox, on a local slot, or, when nothing else works, locally. Programs
that aren't listed are not intercepted at all.

.. _remote-tests:

Tests
~~~~~

``[daemon] remote_tests`` lists test commands that may run on helpers. Each one is a
list: the program, then its first arguments:

.. code-block:: toml

   [daemon]
   remote_tests = [["python3", "-m", "pytest"], ["*/build/unit_tests"]]

Here, ``python3 -m pytest -v tests/a`` can run on a helper. Other Python scripts are left
alone. The program is a file name or a path, as in ``remote_tools``. The arguments must be
the same as in the list, without ``*``.

Tests differ from other jobs:

* **A failed test stays failed.** Other jobs that fail on a helper run again on your
  machine. For a test, this would hide that it only fails sometimes.
* **A slow test is not started a second time** on your machine.
* **corefarmd has no time limit for it.** Use the one of your test tool: if it stops the
  test, the test also ends on the helper. The limit of the helper
  (:option:`corefarm-helper --timeout`, 10 minutes by default) still counts.

If the helper fails, or the test reads a file that helpers may not read, the test does run
again on your machine.

A test and all programs it starts run together on one helper, in a :doc:`sandbox
<../security>`. They have their own ``127.0.0.1`` and ``/tmp``. So tests with the same port
don't disturb each other, but a test can't reach servers on your machine. You see the
output when the test ends.

Python also reads its packages. If they are in your home directory, helpers may only read
them if you list the directory in ``exports``. On Debian and Ubuntu, Python also needs
``/etc/python3.12`` (with your version):

.. code-block:: toml

   [daemon]
   exports = ["~/.local/lib/python3.12", "/etc/python3.12"]

A test that waits for a free slot already uses up the time limit of your test tool. So
don't start many more tests at once than the farm has slots.

.. _exclude:

Excluded programs
~~~~~~~~~~~~~~~~~

``[daemon] exclude`` lists programs that corefarm leaves alone, also compilers. It
wins over ``remote_tools`` and ``remote_tests``. The entries look the same, and ``*`` may also be in the
file name.

The programs that an excluded one starts are intercepted as usual. This helps with a
script that has the name of the tool it calls. Here, ``scripts/bin/clang-tidy`` runs
locally, and the real ``clang-tidy`` it starts goes to a helper:

.. code-block:: toml

   [daemon]
   remote_tools = ["clang-tidy"]
   exclude = ["$COREFARM_CONFIG_DIR/scripts/bin/clang-tidy"]

Limits
~~~~~~

A listed program still runs locally when its stdin is a pipe or a file
(``gen < schema.txt``, ``cat x | gen``), because remote jobs get no stdin.

Also:

* Statically linked build tools (rare) bypass ``LD_PRELOAD``. Use the wrapper
  for those.
* Interception happens inside the build tool's processes. Programs started
  with a cleared environment (``env -i``) are not intercepted.

``tasks``
---------

.. code-block:: text

   corefarm tasks FILE [-j N] [--keep-going]

Runs the commands described in a TOML task file, in dependency order and in
parallel, each through ``corefarmd``. See :doc:`../tasks`.

``cache``
---------

.. code-block:: text

   corefarm cache [stats|clear]

Shows (``stats``, the default) or empties (``clear``) the
:doc:`result cache <../cache>`:

.. code-block:: console

   $ /opt/corefarm/corefarm cache stats
   directory: /home/me/.cache/corefarm/results
   enabled:   yes
   entries:   1834
   size:      412.7 MiB of 5120 MiB
   hits:      5210 local, 1834 shared
   misses:    402
   shared:    https://cache.example.com:7710 (read-only)
   uploads:   0
   errors:    0 (shared cache unreachable or refused)
   $ /opt/corefarm/corefarm cache clear
   cleared /home/me/.cache/corefarm/results

Both work while the cache is switched off, on the directory it would use.
``clear`` also resets the counters.

.. _cache-serve:

``cache serve``
---------------

.. program:: corefarm cache serve

.. code-block:: text

   corefarm cache serve --listen ADDR --dir DIR [OPTIONS]

Runs a :ref:`shared cache server <shared-cache>`. It speaks a small subset
of HTTP/1.1, so it can sit behind a reverse proxy:

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Request
     - Answer
   * - ``GET /v1/<key>``
     - ``200`` with the entry, ``404`` if it isn't stored
   * - ``HEAD /v1/<key>``
     - the same without the body
   * - ``PUT /v1/<key>``
     - ``201`` when stored; needs a write token and ``Content-Length``
   * - ``GET /health``
     - ``200``, without a token, for monitoring

``<key>`` is 64 lowercase hex digits; anything else is answered with ``400``.
Missing or unknown tokens get ``401``, a read token used for an upload
``403``, entries larger than 1 GiB or than ``--max-size`` ``413``. The server
logs one line per request on stderr.

.. option:: --listen ADDR

   Address and port to listen on, for example ``0.0.0.0:7710``. Required.

.. option:: --dir DIR

   Directory for the entries; created if missing. Required. Don't share it
   with a client's local cache.

.. option:: --max-size MB

   Size limit. Beyond it, the least recently used entries (by last
   download or upload) are removed. Default: 5120.

.. option:: --tls DIR

   Serve HTTPS with ``DIR/helper.pem`` and ``DIR/helper.key`` (from
   ``corefarm certs``). Clients verify the server against the farm CA. They
   may present a certificate from that CA instead of a token, see
   :option:`--cert-access`.

.. option:: --cert-access LEVEL

   What a valid, unrevoked client certificate from the farm CA allows on its
   own: ``none``, ``read`` or ``write``. Default: ``read``. Tokens work
   either way.

.. option:: --revoked FILE

   Refuse client certificates listed in ``FILE`` (see
   :ref:`revoke-certs`). Default: ``revoked.txt`` in the :option:`--tls`
   directory. Read again whenever it changes.

.. option:: --read-token-file FILE

   Tokens that may download, one per line (``#`` comments allowed). Without
   it, anybody who can connect may download. Write tokens may always
   download.

.. option:: --write-token-file FILE

   Tokens that may upload (and download), one per line. Without it, nobody
   can upload.

.. _certs-command:

``certs``
---------

.. program:: corefarm certs

.. code-block:: text

   corefarm certs init DIR [--san HOST]... [--days N]
   corefarm certs issue --ca DIR --role initiator|helper --name NAME [--out DIR] [--days N] [--san HOST]...
   corefarm certs bundle --ca DIR --name NAME [-o OUT] [--coordinator HOST:PORT]... [--helper HOST:PORT[=SLOTS]]...
                         [--cache URL] [--days N]
   corefarm certs join CODE --role initiator|helper --out DIR
   corefarm certs list DIR
   corefarm certs revoke --ca DIR NAME|FINGERPRINT
   corefarm certs show FILE

The farm's certificate authority; see :doc:`../security` for the whole
lifecycle.

``init``
   Creates a CA in ``DIR`` plus a first helper and a first initiator
   certificate.
``issue``
   Issues a certificate from the CA in ``--ca``: one per developer, CI
   runner or helper, each with its own name. Writes ``ca.pem``,
   ``<role>.pem`` and ``<role>.key`` to ``--out`` (default:
   ``CA-DIR/NAME``), a directory ready for ``--tls``.
``bundle``
   Issues an initiator certificate and packs it with ``ca.pem`` and a
   ``config.toml`` into a :ref:`join bundle <join-bundle>`.
``join``
   Gets the files for a :ref:`join code <join-codes>` from the coordinator into
   ``--out``. The command of *Add a machine* does this for you.
``list``
   Lists the certificates the CA issued: name, role, expiry, fingerprint,
   status.
``revoke``
   Adds all certificates with this name, or the one with this fingerprint,
   to ``CA-DIR/revoked.txt``.
``show``
   Prints name, role, expiry, names and fingerprint of a certificate file.

.. option:: --san HOST

   Extra DNS name or IP address in a helper certificate, for standard HTTPS
   clients. The name ``corefarm-helper`` is always included. Repeatable.

.. option:: --days N

   Validity in days. Default: 1095.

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
  :envvar:`COREFARM_CACHE_SIZE`, :envvar:`COREFARM_CACHE_BASEDIR`: the result cache,
* :envvar:`COREFARM_CACHE_REMOTE`, :envvar:`COREFARM_CACHE_TOKEN`,
  :envvar:`COREFARM_CACHE_REMOTE_READ_ONLY`,
  :envvar:`COREFARM_CACHE_REMOTE_CA`: the shared cache.
* :envvar:`COREFARM_MSVC_CLANG_CL`, :envvar:`COREFARM_MSVC_PCH`,
  :envvar:`COREFARM_MSVC_ZI`, :envvar:`COREFARM_MSVC_JOBS`,
  :envvar:`COREFARM_CL`, :envvar:`COREFARM_CLANG_CL`: MSVC compiles.

``corefarm`` reads the ``[cache]`` section and ``[daemon] socket``,
``remote_tools`` and ``tls`` of the :doc:`configuration file <config-file>`,
and ignores the file if it is broken, so it never breaks a build. If ``corefarmd`` runs with a
``--socket`` option instead, set :envvar:`COREFARM_SOCKET` for your builds.
