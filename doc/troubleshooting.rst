Troubleshooting
===============

Start with ``corefarm doctor``: it checks the daemon, helpers, TLS and cache
and prints the fix for each problem, and ``corefarm doctor -- <build command>``
shows where the first jobs of your build would go and which files aren't
exported (see :doc:`configuration/doctor`). Then the logs: ``corefarmd``
explains every job that didn't run remotely, and ``COREFARM_VERBOSE=1`` makes
the wrapper print the same reasons into your build output.

.. _doctor-problems:

Problems that doctor finds
--------------------------

A ``✗`` keeps jobs from going to helpers. The fix is below it. The exit code is then
1. Here, one helper can't be reached:

.. code-block:: text

   Helpers
     ✓ helper buildbox1:7700: linux/x86_64, 16 slots, sandbox yes
     ✗ helper buildbox2:7700: linux/x86_64, 16 slots, sandbox yes: unreachable: Connection refused
         fix:
           check that corefarm-helper runs on buildbox2:7700 and listens on a reachable address
   ...
   1 problems keep jobs from going to helpers (1 warnings); fixes are above.

Here, the build reads files outside of the project:

.. code-block:: console

   $ /opt/corefarm/corefarm doctor -- make -j40
   ...
   Command
     · traced `make -j40`: stopped the build after 3 intercepted commands
     ✓ gcc src/main.c: recognized, would run on a helper in exec mode
     ✗ 2 files it reads are not exported: the remote result would be discarded
         project root (exported): /home/me/my-project
         /home/me/sdk/include/board.h
         /home/me/sdk/include/regs.h
         fix:
           add to /home/me/.config/corefarm/config.toml, then restart corefarmd:
             [daemon]
             exports = ["/home/me/sdk"]

Nothing runs remotely
---------------------

``corefarmd`` logs nothing at all
   ``corefarm`` can't find the daemon and silently compiles locally. Check
   that both use the same endpoint:

   .. code-block:: console

      $ COREFARM_VERBOSE=1 /opt/corefarm/corefarm cc -c x.c -o x.o
      corefarm: corefarmd not reachable at /run/user/1000/corefarm.sock (...); running locally

   Start ``corefarmd``, or set :envvar:`COREFARM_SOCKET` to the same value for
   both.

Only ``local`` lines
   All jobs fit into ``--local-slots``. Raise ``make -j`` above the local slot
   count, or start the daemon with ``--local-slots 0`` to test helpers.

``helper ... unreachable``
   Network, firewall, wrong port, or the helper only listens on loopback (the
   default). Start it with ``--listen 0.0.0.0:7700``.

Jobs aren't intercepted with ``corefarm run``
   The summary then says ``no compiler calls were intercepted`` and lists the
   intercepted names. By default every C/C++ compiler name is intercepted
   wherever it is installed, including cross compilers called by absolute
   path (``/opt/sdk/bin/arm-none-eabi-gcc``). A compiler with another name
   needs ``--intercept @compilers,NAME``. The build tool may also be
   statically linked, or clear the environment: use the wrapper
   (``CC="corefarm gcc"``) instead.

Almost everything runs locally although helpers are idle
   corefarmd fills its local slots first, so a build needs more parallel jobs
   than local slots to use helpers. ``corefarm run`` sets ``MAKEFLAGS=-jN``
   and ``CMAKE_BUILD_PARALLEL_LEVEL=N`` (local plus helper slots) unless they
   are set, which covers ``make`` and ``cmake --build``. Tools that pick their
   own default, such as ``ninja`` or a meta build tool calling it, need
   ``-j N`` on their command line; the summary says so when no more jobs than
   local slots ever ran at once::

      [corefarm] hint: never more than 8 jobs ran at once, so the 6 helper slots stayed idle; build with -j 14 (...)

Fallback messages
-----------------

``job used <path>, which is not exported; add `exports = ["<dir>"]` ...``
   A sandboxed job read an existing file outside the project, the system
   directories, the compiler's installation and the exported directories.
   Typical causes: headers in your home directory, compiler wrappers in
   ``~/bin``, a ``PATH`` entry in your home directory that contains the tool,
   a toolchain that ``auto_export_toolchain`` didn't find. The message names
   the line to add to the :doc:`configuration file
   <configuration/config-file>` (restart ``corefarmd`` afterwards), or use
   ``corefarm run --export DIR`` / :envvar:`COREFARM_EXPORT` for one build.
   When the path is in another repository of your workspace, the message
   also suggests marking the workspace root with ``.corefarm-root`` (see
   :ref:`project-root`).

   corefarmd remembers the failure: later jobs with the same compiler (when
   the path belongs to its installation), or with an argument pointing to
   another unexported path there, run locally right away instead of trying a helper
   first. The memory ends when the path is exported or corefarmd restarts.

``output <path> is outside project <dir>``
   The job wrote outside its :ref:`project <project-root>`, for example
   ``-o ../build/x.o`` with the build directory next to the source tree. Put
   an empty ``.corefarm-root`` file in a common parent of sources and build
   directory, so both are in the same project (see :ref:`project-root`).

``<arg> is in a directory private to each machine, outside the project``
   An argument refers to ``/tmp`` or ``/dev/shm`` outside the job's
   :ref:`project <project-root>`. Those directories are private to each
   sandbox, so a helper would not find such a source file (``cc1: fatal
   error: ... No such file or directory``) and would drop such an output.
   Typical case: a build directory under ``/tmp`` with the sources in another
   ``/tmp`` directory. Move the build directory out of ``/tmp``, or put a
   ``.git`` marker in a common parent of sources and build directory.

``remote failed, local retry``
   The job exited with an error on the helper and was run again locally;
   the local result counts. If the local run succeeded, something differs on
   the helper (toolchain, missing files); ``corefarmd``'s log shows the
   helper's exit code. Real compile errors show up here too, once per failing
   file.

``... local run finished first``
   The remote job was late (slow helper, or one the coordinator dropped), so
   it was started locally as well and the local run won. Many of these for
   one helper mean it is overloaded or its link is slow; see
   :option:`corefarmd --straggler-secs`.

``<helper>: no heartbeat for 10 s (helper stopped or unreachable)``
   The helper stopped answering during a job (crashed, suspended, network
   down). It is skipped for 30 seconds and its jobs run locally. Raise
   :option:`corefarmd --stall-timeout` if a busy network causes false alarms.

``no helper has arm-none-eabi-gcc 12.2.1 for arm-none-eabi``
   No helper offers a GCC of the same release (see :ref:`toolchain-matching`).
   Run :option:`corefarm-helper --list-toolchains` on a helper and compare the
   ``--version`` line with your compiler's. Install the same SDK release on
   the helper and register it with :option:`corefarm-helper --toolchain` or
   :option:`corefarm-helper --toolchain-dir`. ``corefarmd`` logs these jobs
   as ``local ... (no helper has ...)``.

``specs file <file> is not part of the toolchain``
   ``-specs=`` names a file outside the compiler's installation. Only specs
   files of the toolchain can be used remotely (see :ref:`specs-files`); move
   the options into compiler flags, or accept local compiles.

``response file <file> could not be read``
   A ``@file`` argument that doesn't exist (yet) or isn't UTF-8.

``<file>: only C and C++ sources compile remotely``
   Assembler sources and other languages run locally in compile mode.

``<helper> rejected job: ...``
   The helper can't run this job, for example compile mode without a matching
   compiler, or a protocol version mismatch. The message has details.

``<helper>: ... (helper marked down)``
   The connection failed during the job. The helper is skipped for 30 seconds.

Helper says ``sandbox: no``
---------------------------

The line before it gives the reason. See :ref:`sandbox-requirements`. Common
ones:

``unshare(user, mount): Operation not permitted``
   Unprivileged user namespaces are disabled (Ubuntu AppArmor, sysctl, or a
   container's seccomp profile).

``open /dev/fuse: ...``
   FUSE is missing or not accessible to the helper's user.

``refusing to sandbox jobs as root``
   Run the helper as a normal user.

``network isolation unavailable: ...``
   See :ref:`troubleshoot-netns`.

.. _troubleshoot-netns:

Network namespace problems
--------------------------

Exec jobs run in their own network namespace (see :ref:`network-isolation`).
The helper checks at startup that it can create one and bring its loopback
interface up. If that fails, the helper never runs a job unisolated:

* without :option:`corefarm-helper --allow-network` it logs
  ``exec jobs disabled: network isolation unavailable: <reason>`` and takes
  compile-mode jobs only;
* with it, it warns and runs only jobs whose initiator asked for the network;
  the others are rejected with ``network isolation is not available on this
  helper`` and run locally.

Common reasons:

``unshare(net): Operation not permitted``
   A seccomp profile or security module forbids new network namespaces even
   inside the user namespace. In containers, allow ``unshare``/``clone`` with
   ``CLONE_NEWNET`` in the seccomp profile, or run the helper outside the
   container.

``bring up loopback: SIOCSIFFLAGS lo: ...``
   The namespace was created but its loopback interface couldn't be
   configured. Check the kernel log; this points at a restrictive security
   module.

A job fails or behaves differently remotely because it needs the network
(downloads, license servers, a remote cache)? Either keep it local, or
allow the network on the helpers that may be used for it and ask for it on
the initiator, for that command only (:envvar:`COREFARM_ALLOW_NETWORK`) or
for all jobs (:option:`corefarmd --allow-network`).

Exec jobs are slow
------------------

The first job on a fresh helper
   It fetches the toolchain: typically 20–150 MB, depending on the compiler.
   Large files are fetched block by block, only as far as they are read (see
   :ref:`block-transfer`), so the 200+ MB ``locale-archive`` costs a few
   blocks. Later jobs use the helper's cache. A small ``--cache-size`` causes
   repeated fetches. The helper's log line per job shows what was fetched.

Find out what a job reads
   Start the helper with :envvar:`COREFARM_FS_TRACE`:

   .. code-block:: console

      $ COREFARM_FS_TRACE=/tmp/fs-trace.log /opt/corefarm/corefarm-helper --listen ...

   Every file request of every job is appended to the file:

   .. code-block:: text

      Stat("/usr/bin/gcc") -> Ok((File, Some(...)))
      Read { path: "/usr/lib/gcc/x86_64-linux-gnu/12/cc1", ... } -> Ok("/var/lib/corefarm/cas/...")
      Stat("/home") -> Ok((Opaque, None))

   The same file shows up for the job that needs an unexported path, which
   helps find the cause of ``not exported`` fallbacks.

MSVC compiles
-------------

``cl`` compiles always run locally
   ``COREFARM_VERBOSE=1`` prints the reason, such as ``/ZI: edit and
   continue needs the shared PDB`` or ``/Yu: uses a precompiled header``. See
   :doc:`examples/visual-studio` for the options that keep a compile local
   and how to change that (:envvar:`COREFARM_MSVC_ZI`,
   :envvar:`COREFARM_MSVC_PCH`).

Jobs run locally although helpers are idle
   No helper has a fitting compiler. Check the ``corefarmd`` log: each helper
   line lists its MSVC toolchains (``clang-cl 17.0.6``, ``cl 19.38.33135``).
   A ``cl.exe`` helper needs exactly your version and architecture. With
   :envvar:`COREFARM_MSVC_CLANG_CL` set to ``0``, and for ``/GL``, ``clang-cl``
   helpers don't count.

``corefarm: cannot find the real cl.exe in PATH``
   The ``corefarm`` copy named ``cl.exe`` (for MSBuild) only finds itself.
   Set :envvar:`COREFARM_CL` to the full path of the real ``cl.exe``.

``remote compile of <file> failed; compiling locally``
   The helper's compiler reported an error, so the source was compiled again
   on your machine. If the local compile succeeds, the helper's compiler
   disagrees with yours, typically ``clang-cl`` with an MSVC-only extension
   or a warning turned into an error by ``/WX``. Such sources keep working,
   just more slowly. Set :envvar:`COREFARM_MSVC_CLANG_CL` to ``0`` to avoid
   ``clang-cl``.

Results differ from local builds
--------------------------------

Exec mode runs your own toolchain and produces byte-identical results. In
compile mode the helper's compiler is used: make sure it has the same version
as yours (see :doc:`examples/mixed-os`), or set ``COREFARM_NO_EXEC`` only
where needed.

Reporting bugs
--------------

Open an issue at https://github.com/thorsten-klein/corefarm/issues with the
``corefarmd`` and helper logs, your OS versions, and the command that failed.
