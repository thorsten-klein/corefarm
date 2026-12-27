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

.. envvar:: COREFARM_EXEC

   Used by ``corefarm``. Extra programs (by name, separated by ``:`` or
   ``,``) that may run remotely in the sandbox. ``corefarm run --exec`` sets
   it. Example: ``COREFARM_EXEC=protoc:flatc``.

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

.. envvar:: COREFARM_CONFIG

   Used by all programs. The :doc:`configuration file <config-file>` to read.
   When set, no other file is considered; ``corefarmd``,
   ``corefarm-helper`` and ``corefarm-coordinator`` refuse to start if it
   doesn't exist.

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

None of the ``COREFARM_*`` variables are passed to sandboxed jobs.
