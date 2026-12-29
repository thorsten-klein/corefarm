How it works
============

Components
----------

.. list-table::
   :header-rows: 1
   :widths: 18 14 68

   * - Binary
     - Runs on
     - Role
   * - ``corefarm``
     - initiator
     - Compiler wrapper (``corefarm gcc ...``) and interceptor
       (``corefarm run -- make``). Asks ``corefarmd`` for a slot and runs the
       job locally or remotely.
   * - ``corefarmd``
     - initiator
     - Scheduler daemon, one per user. Hands out local slots first, then
       helper slots. Serves files to sandboxed jobs, checks their results,
       handles failures.
   * - ``corefarm-helper``
     - helper
     - Runs jobs: sandboxed (exec mode) or as plain compiles in a scratch
       directory (compile mode).
   * - ``corefarm-coordinator``
     - any one machine (optional)
     - Knows all helpers and tells initiators which ones to use. Web UI for
       runtime settings and a build monitor. Jobs don't pass through it.

The *initiator* is the machine where the build runs. A machine can be both an
initiator and a helper.

Lifecycle of a job
------------------

#. The build tool starts a compiler. With ``corefarm run`` an ``LD_PRELOAD``
   library turns ``gcc -c a.c -o a.o`` into ``corefarm gcc -c a.c -o a.o``;
   with the wrapper, your build files already say so.
#. ``corefarm`` decides whether the job *can* be distributed (a compile with
   ``-c`` or ``-S``, or a program listed with ``--exec``) and which modes are
   possible. Anything else, such as linking, runs locally right away.
#. With the :doc:`result cache <cache>` enabled, ``corefarm`` looks the
   compile up there. A hit writes the stored object file and is done.
#. ``corefarm`` asks ``corefarmd`` for a slot. ``corefarmd`` answers with a
   free local slot, or a helper slot and the mode to use, or makes the job
   wait until a slot frees up.
#. The job runs. The result (exit code, stdout, stderr, written files) is
   applied on the initiator exactly as if the job had run locally.
#. If anything goes wrong on the way, ``corefarmd`` answers *fallback* and
   ``corefarm`` runs the job locally.

Exec mode (Linux)
-----------------

The helper runs your original command, unchanged, inside a sandbox whose root
file system is *your machine's*, served on demand:

.. code-block:: text

    initiator (your machine)                       helper
   ┌──────────────────────────────────────┐       ┌───────────────────────────────────────┐
   │ corefarm run -- make -j64            │       │ corefarm-helper                       │
   │  └─ gcc -c a.c -o a.o  (intercepted) │       │  └─ sandbox: user + mount namespace   │
   │       │ 1. ask for a slot            │       │      /      overlayfs                 │
   │       ▼                              │       │       ├─ upper: tmpfs (job's writes)  │
   │     corefarmd ── 2. job: argv, env, ─┼──────▶│       └─ lower: FUSE view of the      │
   │       │          cwd                 │       │          initiator's files            │
   │       │                              │       │      3. gcc -c a.c -o a.o             │
   │       │◀─ 4. stat/readdir/read ──────┼───────┼─ (misses only; content cache by      │
   │       │   (exported paths only)      │       │     BLAKE3 hash)                      │
   │     5. apply written files ◀─────────┼───────┼─ changed files, exit code, output    │
   └──────────────────────────────────────┘       └───────────────────────────────────────┘

* **No toolchain on helpers.** The sandbox runs *your* compiler, assembler and
  libraries, so results are byte-identical to a local build, even with
  different distributions on helper and initiator.
* **Lazy.** Only files the job actually opens are transferred. A typical C
  compile touches a few hundred files.
* **Cached by content.** Every file is identified by its BLAKE3 hash. A helper
  stores each file once in its content cache (``--cache-size``) and serves all
  later jobs, from any initiator, from there. Metadata of system directories
  (``/usr`` and friends) is also cached per daemon session.
* **Writes are captured.** All writes go to a throwaway overlay. After the job,
  the helper sends back created, changed and deleted files; ``corefarmd``
  checks them (see :ref:`export-policy`) and ``corefarm`` applies them.
* **Large files go block by block.** See :ref:`block-transfer`.
* **Compressed.** File contents are compressed with zstd on the wire.
* **No network.** Jobs run in their own network namespace with only loopback,
  unless initiator and helper both allow the network (see
  :ref:`network-isolation`).

Requirements: initiator and helper are Linux on the same CPU architecture, and
the helper supports unprivileged user namespaces, FUSE and overlayfs (see
:ref:`sandbox-requirements`).

.. _block-transfer:

Large files: block-wise transfer
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Files smaller than 2 MiB travel whole. Larger ones (compiler binaries,
``libLLVM``, the 200+ MB ``locale-archive``, big generated sources or data
files) are split into blocks:

* ``corefarmd`` cuts each large file into blocks of 256 KiB to 4 MiB (about
  1 MiB on average) with *content-defined chunking*: a rolling hash over the
  last 64 bytes decides where a block ends, so the boundaries follow the
  content, not fixed offsets. Each block is identified by its BLAKE3 hash.
  The block list is computed once per file version, in the same pass as the
  file's hash.
* When a job opens a large file, the helper gets only the block list. Reads,
  including page faults of ``mmap``-ed files, fetch the blocks they touch.
  Sequential reads fetch two more blocks in the same request, so the next
  reads find them local.
* Blocks are stored in the helper's content cache under their hash, like
  whole files. Parallel jobs needing the same block wait for one transfer.

The effect:

* Reading a little of a large file costs a block or two. A job that reads
  1 KiB from the middle of a 50 MiB file transfers under 2 MiB; a fresh
  helper running ``sh`` fetches about 11 MiB instead of shipping the whole
  ``locale-archive``.
* **Delta transfer.** When a large file changes, blocks whose bytes didn't
  change keep their hash and are not transferred again, even when an
  insertion shifted them. After editing a 40 MiB file in two places, the
  next job that reads all of it fetches two blocks (under 4 MiB) instead of
  40 MiB.

Every block is checked against its hash, on the initiator before sending and
on the helper before storing. A file that changes while a job reads it fails
the read (``ESTALE``) instead of mixing versions.

Both sides log what this saves. ``corefarmd`` reports the content it served
per job, before and after compression; the helper reports how much file
content the job asked for, how much it actually fetched, and how many blocks
came from its cache:

.. code-block:: text

   [corefarmd] remote 10.0.0.11:7700 exec sh -c ... 68ms (served 1886 KiB, 1825 KiB on the wire)
   [corefarm-helper] 10.0.0.5:50412 exec sh -c ... exit=0 outputs=0 network=isolated (files 270.5 MiB, fetched 1.8 MiB (1.8 MiB on the wire), blocks 1 fetched / 12 cached) 100ms

Compile mode (any OS)
---------------------

The initiator preprocesses the source (``gcc -E``), the helper compiles the
preprocessed file with *its own* compiler and returns the object file:

.. code-block:: text

    initiator                                      helper
   ┌────────────────────────────────────────────┐ ┌────────────────────────┐
   │ corefarm gcc -c a.c -o a.o                 │ │ corefarm-helper        │
   │   1. preprocess locally (gcc -E)           │ │                        │
   │   2. send preprocessed source ─────────────┼▶│ 3. gcc -c input.i      │
   │   5. write a.o ◀───────────────────────────┼─┼─ 4. object + output    │
   └────────────────────────────────────────────┘ └────────────────────────┘

Used for macOS and Windows, mixed-OS pools, and helpers without sandbox
support. The helper needs the same compiler (and version) as the initiator, or
clang, which can compile for any target (see :doc:`examples/mixed-os`).
Dependency files (``-MD``, ``-MMD``) are written during local preprocessing.

Response files (``@file``, as CMake and Ninja write them) are expanded by
``corefarm`` before the command line is analyzed, with GCC's quoting rules
and nesting, so these compiles are distributed like any other and logged by
their source file.

These run locally in compile mode: linking and anything without ``-c``,
``-E``, ``-M``, ``-MM``, ``-fsyntax-only``, ``-x <lang>``, response files
that can't be read, ``-save-temps``, specs files from outside the toolchain,
assembler sources and host-dependent flags such as ``-march=native``. For
``-c`` compiles, the reason is printed with :envvar:`COREFARM_VERBOSE` and
counted in the build summary's fallback reasons.

.. _toolchain-matching:

GCC toolchain matching
~~~~~~~~~~~~~~~~~~~~~~

A different compiler release can produce different code without any error,
so a GCC compile only goes to a helper with *the same* GCC:

* Each helper lists its GCC toolchains at startup: the drivers registered with
  :option:`corefarm-helper --toolchain` (or ``[helper] toolchains``), every
  GCC driver on its ``PATH`` (``gcc``, ``arm-none-eabi-gcc``, ``gcc-12``, ...)
  and those found in SDK directories (:option:`corefarm-helper
  --toolchain-dir`, ``DIR/bin``, ``DIR/*/bin``, ``DIR/*/*/bin``). For each it
  records the target (``-dumpmachine``), the version (``-dumpfullversion``),
  the first line of ``--version`` without the program name (vendors put the
  SDK release there, e.g. ``(Example SDK 1.0) 12.2.1``), and a fingerprint
  of the driver and ``cc1`` binaries.
* ``corefarm`` determines the same for the compiler you call (cached per
  binary in ``~/.cache/corefarm/toolchains``).
* ``corefarmd`` gives the compile only to helpers with a toolchain of the same
  target, version and ``--version`` line. With ``[daemon] toolchain_match =
  "exact"`` (:option:`corefarmd --toolchain-match`) the fingerprint must match
  too; that only holds for the same installation on the same host OS, so leave
  it at ``"version"`` for Windows initiators with Linux helpers.
* The helper compiles with the matching toolchain's own path. The driver name
  doesn't matter: ``arm-none-eabi-gcc.exe`` on Windows matches
  ``/opt/sdk-1.0/bin/arm-none-eabi-gcc`` on Linux.
* No helper with that toolchain: the job runs locally (or in exec mode, which
  uses your own compiler), and the reason names what is missing:
  ``no helper has arm-none-eabi-gcc 12.2.1 for arm-none-eabi``.

clang has no such registry: helpers with clang compile for any target with
``--target=``.

.. _specs-files:

Specs files
~~~~~~~~~~~

``-specs=`` / ``--specs=`` (``nano.specs``, ``nosys.specs``, ...) work in
compile mode when the file belongs to the toolchain: ``corefarm`` checks that
the compiler finds it in its own directories (``-print-file-name``) and sends
just the file name; the helper looks it up in its identical toolchain and
refuses any file outside that toolchain. A specs file can make GCC run
arbitrary programs, so specs files of the project or anywhere else are never
sent: such compiles run locally (``specs file ./my.specs is not part of the
toolchain``), or in exec mode on Linux.

MSVC compiles
~~~~~~~~~~~~~

``cl.exe`` and ``clang-cl`` compiles use compile mode too, with a few
differences (details in :doc:`examples/visual-studio`):

* ``corefarm`` parses ``cl``-style options and response files, and splits an
  invocation with several sources into one job per source.
* Preprocessing (``cl /E``) runs locally with the original options, so
  ``/showIncludes`` output appears as usual.
* ``/Zi`` is compiled as ``/Z7``: debug info goes into the object instead of
  a PDB shared by all compiles, which only works on one machine.
* Helpers report which MSVC-compatible compilers they have. ``corefarmd``
  sends a job only to a helper with exactly the initiator's ``cl.exe``
  version and architecture, or with ``clang-cl``, which compiles for the
  initiator's target and ``cl.exe`` version
  (``--target=x86_64-pc-windows-msvc19.38.33135``).
* A failed remote compile is redone locally, and that result counts, since
  the helper may have used a different compiler than the initiator.

Choosing a mode
---------------

``corefarmd`` probes every helper at startup and periodically afterwards
(helpers from a coordinator are described by the coordinator instead). Each
helper reports its platform, slot count and whether it can sandbox. For each
job:

* **exec** if the job allows it, the helper can sandbox, and the helper has
  the same OS and architecture as the initiator;
* otherwise **compile** if the job is a compile (for MSVC compiles, only on
  helpers with a fitting ``cl.exe`` or ``clang-cl``);
* otherwise the job waits for another helper or runs locally.

``COREFARM_NO_EXEC=1`` disables exec mode on the initiator.

Scheduling
----------

* **Local first.** ``--local-slots`` jobs run on your machine before any job
  goes to a helper. ``--local-slots 0`` sends everything to helpers.
* **Then helpers** with free slots. Helpers that can run the job in the sandbox
  come first, then those with the same system (OS and architecture), then all
  others. Among equal ones, the one with the most free slots wins. So a Linux
  build uses Windows helpers only when no Linux helper has a free slot. To never
  mix them, use :ref:`pools`.
  Helpers come from ``--helper`` options, from a
  :doc:`coordinator <configuration/corefarm-coordinator>`, or both.
* **Wait** when all slots are busy. Make's ``-j`` should roughly match the sum
  of all slots.
* **Unreachable helpers** are skipped for 30 seconds and re-probed in the
  background.
* **Paused helpers** (outside their ``--schedule``, above ``--max-load``,
  disabled in the coordinator) reject new jobs; those jobs run locally, and
  the helper is skipped for 30 seconds. A coordinator stops offering them.
* **Limits per initiator.** A coordinator can cap how many helper slots one
  initiator uses at once, and keep busy or low-memory helpers out of the pool.
* **No helper at all?** If no local slots are configured and no capable helper
  is reachable, jobs run locally anyway instead of waiting forever.

Fallbacks
---------

corefarm prefers a correct local build over a fast broken one. A job falls
back to local execution when:

* ``corefarmd`` isn't running (silent, unless ``COREFARM_VERBOSE`` is set),
* the helper is unreachable, rejects the job (for example because it paused),
  stops sending heartbeats, or doesn't deliver within ``--timeout``,
* the job used an existing file that isn't exported, or wrote outside the
  project (exec mode),
* an argument names a path in a directory that is private to each machine
  (``/tmp``, ``/dev/shm``) outside the project, such as ``-o /tmp/x.o`` or a
  source file in another ``/tmp`` directory (exec mode),
* the job failed remotely (see *local retry* below).

.. _never-waiting:

Never waiting on a helper
~~~~~~~~~~~~~~~~~~~~~~~~~

A helper that stops (crashed, suspended, network gone) must not hold up the
build:

* **Heartbeats.** While a job waits or runs, the helper sends a heartbeat
  every 2 seconds. If ``corefarmd`` hears nothing for ``stall_timeout``
  (default 10 s), the helper is marked down and its jobs run locally.
* **Speculation.** A remote job that is *late* is started locally as well,
  and whichever result comes first is used. A job is late when its helper is
  no longer offered by the coordinator or was marked down, or when it runs
  longer than ``max(straggler_secs, 4 × median)`` of recent jobs of the same
  kind (same mode and program; ``2 × straggler_secs`` until there are a few).
  ``straggler_secs`` defaults to 30. If the local run finishes first, the
  remote attempt is cancelled and its result is never applied. If the remote
  result comes first, the local run is killed, together with everything it
  started, before the remote outputs are written. Only the winner's output
  reaches the terminal. The local twin doesn't take a local slot, so a few
  late jobs briefly use one CPU more each.
* **Timeout.** ``timeout`` (default 300 s) caps a remote attempt as a last
  resort.

Local retry
~~~~~~~~~~~

A job that exits with an error on a helper runs once more locally, and only
the local run's output and exit code count. A problem only the helper has
(a missing file in its sandbox, a broken toolchain) therefore never fails the
build, and real compile errors are reported exactly as a local compiler
reports them, at the cost of compiling a failing file twice. These count as
fallbacks with the reason ``remote failed, local retry``. Switch it off with
``retry_failed_locally = false`` in ``[daemon]``,
:option:`corefarmd --no-local-retry` or ``COREFARM_RETRY_FAILED_LOCALLY=0``
in ``corefarmd``'s environment. MSVC compiles always get a local retry (see
above).

.. _project-root:

The project
-----------

``corefarmd`` derives the *project* of each job from its working directory.
Sandboxed jobs may read and write inside the project; see
:ref:`export-policy`. Walking up from the working directory, the first rule
that matches wins:

#. :envvar:`COREFARM_PROJECT_ROOT`, if it contains the working directory;
#. the nearest directory holding a file named ``.corefarm-root`` (its
   content doesn't matter);
#. the nearest directory holding one of the names in ``[daemon]
   project_markers`` (empty by default);
#. a *workspace* of several repositories (``[daemon] detect_workspace``, on
   by default), see below;
#. the nearest directory holding a ``.git`` entry (a directory or a file, so
   submodules and worktrees work);
#. the working directory itself.

Your home directory, its parents and ``/`` are never a project, whatever
markers they hold.

**Workspaces.** Builds that use several repositories side by side (an
application, an OS and some modules, each a git repository, managed by a
manifest tool or by hand) need all of them in one project. A *workspace
directory* is a directory without ``.git`` of its own in which at least two
direct subdirectories are git repositories. corefarmd looks for one:

* at the parent of the repository the working directory is in
  (``ws/app/build`` → ``ws``), or
* when the working directory isn't in a repository (``ws/build``), at the
  working directory and its parents, taking the first one.

From there it moves up while the parent is a workspace directory too
(``ws/modules/hal`` → ``ws/modules`` → ``ws``), and stops early at a
workspace directory that holds a hidden directory other than ``.git``, where
manifest tools keep their state.

The rule can take in too much when a workspace lies in a directory that holds
two or more other repositories directly (``~/work/ws`` next to
``~/work/project1``, ``~/work/project2``, without a manifest state directory
in ``ws``): the project becomes ``~/work``. It also treats any directory of
repositories (``~/src/a``, ``~/src/b``) as one project. Both only widen what
sandboxed jobs may read and write. To decide yourself, put an empty
``.corefarm-root`` file into the right directory, or turn the rule off with
``detect_workspace = false``. corefarmd logs the project it uses, and the
rule that found it, the first time a job runs in it:

.. code-block:: text

   [corefarmd] project /home/me/ws (found by: workspace of several repositories)
