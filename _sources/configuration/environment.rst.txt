Environment variables
=====================

.. envvar:: COREFARM_SOCKET

   Used by ``corefarm`` and ``corefarmd``. The daemon endpoint; see
   :option:`corefarmd --socket` for the defaults. Takes precedence over
   ``[daemon] socket`` in the configuration file. Set it in both places, or
   in neither.

.. envvar:: COREFARM_VERBOSE

   Used by ``corefarm``. When set, the wrapper prints why a job runs locally
   (no daemon, fallback reason) on stderr.

.. envvar:: COREFARM_AUTOSTART

   Used by ``corefarm``. ``0`` (or ``false``, ``no``, ``off``): don't start
   ``corefarmd`` in the background when it isn't running; any other value: do,
   even if ``[daemon] autostart = false``. Default: on. See
   :doc:`doctor`.

.. envvar:: COREFARM_EXEC

   Used by ``corefarm``. Extra programs (names or paths, separated by
   ``:`` or ``,``) that may run remotely in the sandbox, in addition to
   ``[daemon] remote_tools``. ``corefarm run --exec`` and ``corefarm tasks``
   set it. Example: ``COREFARM_EXEC=protoc:flatc``.

.. envvar:: COREFARM_EXPORT

   Extra directories remote jobs of this build may read, colon-separated.
   ``~`` and ``$VAR`` are expanded. The wrappers send them to ``corefarmd``
   with each exec job, adding to its own exports. ``corefarm run --export
   DIR`` appends to it.

.. envvar:: COREFARM_PROJECT_ROOT

   The :ref:`project <project-root>` of this build's jobs, instead of the
   detected one. Used only when it contains the job's working directory; never
   your home directory or ``/``.

.. envvar:: MAKEFLAGS

   Set by ``corefarm run`` for the build to ``-jN``, together with
   ``CMAKE_BUILD_PARALLEL_LEVEL=N``, ``N`` being ``corefarmd``'s local plus
   helper slots. Only when ``corefarmd`` has helpers and the variable is
   unset.

.. envvar:: COREFARM_ALLOW_NETWORK

   Used by ``corefarm``. When set to anything but empty or ``0``, exec-mode
   jobs started with it ask for network access in the sandbox, for example
   ``COREFARM_ALLOW_NETWORK=1 corefarm run --exec npm -- make``. Only helpers
   started with :option:`corefarm-helper --allow-network` grant it. See
   :ref:`network-isolation`.

.. envvar:: COREFARM_NO_EXEC

   Used by ``corefarm``. When set, exec mode is never used; compiles use
   compile mode, other programs run locally.

.. envvar:: COREFARM_CACHE

   Used by ``corefarm``. Turns the :doc:`result cache <../cache>` on when set
   to anything but ``0`` or empty, and off when set to ``0``. Overrides
   ``[cache] enabled`` in the configuration file. Default: off.

.. envvar:: COREFARM_CACHE_DIR

   Used by ``corefarm``. The result cache directory. Default:
   ``$XDG_CACHE_HOME/corefarm/results``, else ``~/.cache/corefarm/results``
   (Windows: ``%LOCALAPPDATA%\corefarm\results``).

.. envvar:: COREFARM_CACHE_SIZE

   Used by ``corefarm``. Size limit of the result cache in MB. Default: 5120.

.. envvar:: COREFARM_CACHE_REMOTE

   Used by ``corefarm``. The :ref:`shared cache server <shared-cache>`:
   ``http://host:port`` or ``https://host:port``, optionally with a path
   prefix. Overrides ``[cache] remote``. Setting it enables the result cache
   unless :envvar:`COREFARM_CACHE` is ``0``.

.. envvar:: COREFARM_CACHE_TOKEN

   Used by ``corefarm``. Bearer token for the shared cache server. Overrides
   ``[cache] remote_token``.

.. envvar:: COREFARM_CACHE_REMOTE_READ_ONLY

   Used by ``corefarm``. When set to anything but ``0`` or empty, results
   are downloaded from the shared cache but never uploaded. Overrides
   ``[cache] remote_read_only``.

.. envvar:: COREFARM_CACHE_REMOTE_CA

   Used by ``corefarm``. CA certificate that signed an ``https`` shared
   cache server's certificate. Overrides ``[cache] remote_ca``. Default:
   ``ca.pem`` in the ``[daemon] tls`` directory.

.. envvar:: COREFARM_CACHE_BASEDIR

   Used by ``corefarm``. Base directories for the result cache, separated by
   ``:`` (``;`` on Windows): checkouts and SDK installs whose location
   shouldn't matter for cache hits. Overrides ``[cache] base_dir``. See
   :ref:`base-dir`.

.. envvar:: COREFARM_MSVC_CLANG_CL

   Used by ``corefarm``. Set to ``0`` to compile ``cl.exe`` jobs only on
   helpers with exactly the same ``cl.exe``, never with ``clang-cl``.
   Default: ``clang-cl`` may stand in. See :doc:`../examples/visual-studio`.

.. envvar:: COREFARM_MSVC_PCH

   Used by ``corefarm``. ``expand``: distribute sources that use a
   precompiled header (``/Yu``) by compiling them without it. Default: such
   sources compile locally.

.. envvar:: COREFARM_MSVC_ZI

   Used by ``corefarm``. ``z7``: compile ``/ZI`` (edit and continue) sources
   with ``/Z7`` and distribute them. Default: such sources compile locally.

.. envvar:: COREFARM_MSVC_JOBS

   Used by ``corefarm``. How many sources of one ``cl`` invocation are
   compiled at once. Default: twice the number of CPUs.

.. envvar:: COREFARM_CL

   Used by ``corefarm`` when it runs as ``cl.exe``. The real ``cl.exe``.
   Default: the first ``cl.exe`` in ``PATH`` other than the running binary.

.. envvar:: COREFARM_CLANG_CL

   Used by ``corefarm`` when it runs as ``clang-cl.exe``. The real
   ``clang-cl``. Default: as for :envvar:`COREFARM_CL`.

.. envvar:: COREFARM_LOCAL_SLOTS

   Used by ``corefarmd``. Jobs that run on this machine before helpers are
   used, for example ``4`` to keep it responsive. Overrides ``[daemon]
   local_slots``; :option:`corefarmd --local-slots` wins. It is read when
   ``corefarmd`` starts, so restart a running one. Linking and other programs
   that are not distributed don't count.

.. envvar:: COREFARM_RETRY_FAILED_LOCALLY

   Used by ``corefarmd``. ``0`` passes remote failures through instead of
   running the job once more locally; ``1`` turns the retry back on.
   Overrides ``[daemon] retry_failed_locally``.

.. envvar:: COREFARM_SPECULATE

   Used by ``corefarmd``. ``0`` never starts late remote jobs locally as
   well. Overrides ``[daemon] speculate``.

.. envvar:: COREFARM_SUMMARY

   Used by ``corefarm run``. Set to ``0`` to skip the build summary printed
   when the command ends.

.. envvar:: COREFARM_CONFIG

   Used by all programs. The :doc:`configuration file <config-file>` to read
   instead of the user's or the system's; ``corefarmd``,
   ``corefarm-helper`` and ``corefarm-coordinator`` refuse to start if it
   doesn't exist.

.. envvar:: COREFARM_CONFIG_DIR

   Only for use inside a configuration file: the directory of that file, see
   :ref:`config-paths`. Don't set it.

.. envvar:: COREFARM_CONFIGS

   Used by all programs. :ref:`Additional configuration files
   <additional-config-files>`, separated by ``:`` (Windows: ``;``). They are
   merged with the user's or the system's file.

.. envvar:: COREFARM_FS_TRACE

   Used by ``corefarm-helper``. A file to append every file request of
   sandboxed jobs to (one line per request, with the result). For debugging
   fallbacks and performance; see :doc:`../troubleshooting`.

Set internally
--------------

These are set by corefarm itself. Don't set them by hand.

``COREFARM_NESTED``
   Marks processes started by ``corefarm``, so nested compilers aren't
   intercepted again.

``COREFARM_STUB``, ``COREFARM_INTERCEPT``
   Tell the interception library which binary to redirect to and which
   programs to intercept.

``COREFARM_LABEL``
   Set by ``corefarm tasks``: the task id, used as the job's name in the
   ``corefarmd`` log and the coordinator.

``COREFARM_SUMMARY_FILE``
   Where the wrappers of one ``corefarm run`` record their jobs for the
   build summary.

.. envvar:: COREFARM_BUILD

   Set by ``corefarm run`` and ``corefarm tasks``: the build's label (id,
   project, directory, command), passed with each job to the coordinator.

``COREFARM_DOCTOR_TRACE``
   Set by ``corefarm doctor`` for a build it traces: the file the wrappers
   record their command lines in; they then run the program locally.

Autoscale commands
------------------

The coordinator's ``scale_up`` and ``scale_down`` commands get these; see
:ref:`autoscale`.

``COREFARM_ACTION``
   ``scale_up`` or ``scale_down``.

``COREFARM_POOL``
   The pool that needs slots, or the idle helper's pool.

``COREFARM_WANTED_SLOTS``, ``COREFARM_DEMAND``, ``COREFARM_OFFERED`` (``scale_up``)
   How many more slots the pool needs (demand minus offered), the jobs its
   initiators could run on helpers, and the slots it offers now.

``COREFARM_HELPER``, ``COREFARM_HELPER_ADDR`` (``scale_down``)
   Name and address of the idle helper.

None of the ``COREFARM_*`` variables are passed to sandboxed jobs.
