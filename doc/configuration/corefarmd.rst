corefarmd
=========

.. program:: corefarmd

The initiator daemon. Run one per user on every machine where you start
builds. It decides where each job runs, talks to helpers, serves files to
sandboxed jobs and checks their results.

.. code-block:: text

   corefarmd [OPTIONS]
   corefarmd gen-certs DIR

Options
-------

.. option:: --socket ENDPOINT

   Where ``corefarm`` connects. Must match :envvar:`COREFARM_SOCKET` of your
   builds, which it does when both use the default.

   * Unix: a socket path. Default: ``$COREFARM_SOCKET``, else
     ``$XDG_RUNTIME_DIR/corefarm.sock``, else ``/tmp/corefarm-<uid>.sock``.
     Created with mode ``0600``. A stale socket file is replaced; if another
     ``corefarmd`` is listening there, startup fails.
   * Windows: a loopback ``HOST:PORT``. Default: ``$COREFARM_SOCKET``, else
     ``127.0.0.1:7799``.

.. option:: --local-slots N

   Jobs that run on this machine before helpers are used. Default: the
   number of CPUs. ``0`` sends every distributable job to helpers (jobs still
   run locally if no capable helper is reachable).

.. option:: --helper ADDR[=SLOTS]

   A helper's address (``host:port``) and how many jobs to send it at once.
   Default slots: 4. Repeatable. Use the helper's ``--slots`` value, or less
   to leave room for other initiators.

.. option:: --export DIR

   Let sandboxed jobs read ``DIR`` (recursively), in addition to the system
   directories and the project. Repeatable. Use it for SDKs, toolchains or
   shared header trees outside your project, for example
   ``--export /home/me/sdk``. See :ref:`export-policy`.

.. option:: --tls DIR

   Use mutual TLS for all helper connections, with ``DIR/ca.pem``,
   ``DIR/initiator.pem`` and ``DIR/initiator.key``. See :doc:`../security`.

.. option:: --timeout SECS

   Longest time to wait for one remote job. After that, the job runs
   locally. Default: 600.

.. option:: -h, --help

   Show usage.

.. option:: -V, --version

   Show the version.

``gen-certs``
-------------

.. code-block:: text

   corefarmd gen-certs DIR

Creates a farm CA and certificates for helpers and initiators in ``DIR``:
``ca.pem``, ``ca.key``, ``helper.pem``, ``helper.key``, ``initiator.pem``,
``initiator.key``. Refuses to overwrite existing files. See
:doc:`../security`.

Behaviour
---------

* At startup ``corefarmd`` probes all helpers in parallel and logs what each
  reports (platform, sandbox support, slots). Unreachable helpers are probed
  again in the background, so helpers can start after the daemon.
* A helper that fails during a job is skipped for 30 seconds.
* Each job's outcome is logged on stderr, one line per job; see
  :ref:`log-format`.

.. _log-format:

Log format
----------

.. code-block:: text

   [corefarmd] local src/main.c 212ms
   [corefarmd] remote buildbox1:7700 exec src/parser.c 340ms (served 12 KiB)
   [corefarmd] remote buildbox2:7700 compile src/lexer.c 298ms
   [corefarmd] fallback src/gen.c: <reason>

``served`` is the amount of file content this daemon sent to the helper for
the job. It is large for the first job on a fresh helper (the toolchain), and
small afterwards (only changed sources).

Choosing slot counts
--------------------

* ``--local-slots``: your CPU count is a good default. Lower it if you want
  your machine to stay responsive while building, or if preprocessing (compile
  mode) and applying results should have spare CPU.
* ``--helper ...=SLOTS``: the helper's core count. If several initiators share
  a helper, they don't coordinate (yet); the helper queues jobs beyond its own
  ``--slots``.
* ``make -j``: about the sum of all slots. Higher values just make jobs wait
  in ``corefarmd``; that's harmless.
