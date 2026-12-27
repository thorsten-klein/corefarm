Environment variables
=====================

.. envvar:: COREFARM_SOCKET

   Used by ``corefarm`` and ``corefarmd``. The daemon endpoint; see
   :option:`corefarmd --socket` for the defaults. Set it in both places, or
   in neither.

.. envvar:: COREFARM_VERBOSE

   Used by ``corefarm``. When set, the wrapper prints why a job runs locally
   (no daemon, fallback reason) on stderr.

.. envvar:: COREFARM_EXEC

   Used by ``corefarm``. Extra programs (by name, separated by ``:`` or
   ``,``) that may run remotely in the sandbox. ``corefarm run --exec`` sets
   it. Example: ``COREFARM_EXEC=protoc:flatc``.

.. envvar:: COREFARM_NO_EXEC

   Used by ``corefarm``. When set, exec mode is never used; compiles use
   compile mode, other programs run locally.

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
