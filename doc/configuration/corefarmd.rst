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
   to leave room for other initiators. Replaces the ``helpers`` list from the
   :doc:`configuration file <config-file>`.

   You don't need any ``--helper`` when you use :option:`--coordinator`.
   If both list the same address, this entry and its slot count win.

.. option:: --export DIR

   Let sandboxed jobs read ``DIR`` (recursively), in addition to the system
   directories, the project and the compiler's own installation (found
   automatically, see :ref:`export-policy`). Repeatable. Use it for shared
   header trees or tools outside your project, for example
   ``--export /home/me/sdk``. Replaces the ``exports`` list from the
   configuration file. A single build can add directories with ``corefarm
   run --export`` or :envvar:`COREFARM_EXPORT`.

   When a job needs an unexported path, ``corefarmd`` names the exact line
   to add to the configuration file, and later jobs that would fail the same
   way run locally right away (see :doc:`../troubleshooting`).

The configuration file's ``[daemon]`` section has three more settings
without a command line option: ``auto_export_toolchain`` (default ``true``;
see :ref:`export-policy`), and ``project_markers`` and ``detect_workspace``,
which decide what a job's :ref:`project <project-root>` is.

.. option:: --tls DIR

   Use mutual TLS for all helper and coordinator connections, with
   ``DIR/ca.pem``, ``DIR/initiator.pem`` and ``DIR/initiator.key``. See
   :doc:`../security`.

.. option:: --timeout SECS

   Longest time one remote attempt may take. After that, it is abandoned and
   the job runs locally. Default: 300. Late jobs usually run locally long
   before that (see :option:`--straggler-secs`).

.. option:: --stall-timeout SECS

   Helpers send a heartbeat every 2 seconds while a job waits or runs. A
   helper that sends nothing for SECS counts as stopped: it is marked down and
   its jobs run locally. Default: 10, at least 3.

.. option:: --straggler-secs N

   Start a remote job locally as well once it runs longer than
   ``max(N, 4 × median)`` of recent comparable jobs (``2 × N`` until there are
   a few), or as soon as its helper is dropped by the coordinator or marked
   down. The first result wins. Default: 30. See
   :ref:`concepts <never-waiting>`.

.. option:: --no-speculate

   Never start late remote jobs locally as well; wait for the helper until
   the heartbeat or :option:`--timeout` gives up. Also
   ``COREFARM_SPECULATE=0`` or ``[daemon] speculate = false``.

.. option:: --no-local-retry

   Pass remote failures through as they are instead of running the job once
   more locally. Also ``COREFARM_RETRY_FAILED_LOCALLY=0`` or
   ``[daemon] retry_failed_locally = false``.

.. option:: --coordinator ADDR[,ADDR...]

   Get helpers from a :doc:`coordinator <corefarm-coordinator>`
   (``host:port``, usually port 7690) and report every finished job to it.
   The daemon registers as ``user@host``, reports its finished jobs and its
   demand (jobs that could run on helpers) every 2 seconds, gets back the
   usable helpers of its :option:`--pool` and its fair share of them, and
   follows those limits.

   Several coordinators (comma-separated, or the option repeated) are tried
   in order; the first that answers is used. While connected to a later one,
   the daemon tries the first one again every 60 seconds. If none answers,
   the daemon keeps the helpers from the last list and retries every 5
   seconds. See :ref:`coordinator-failover`.

.. option:: --pool NAME

   Use only the coordinator's helpers of this pool. Default: ``default``. A
   pool set for this initiator in the coordinator's UI overrides it. See
   :ref:`pools`.

.. option:: --priority N

   Weight of this initiator when the coordinator shares a pool's slots
   between initiators that have work at the same time. Default: 1. An
   initiator with priority 3 gets three times the slots of one with
   priority 1. A priority set in the UI overrides it. See :ref:`fair-share`.

.. option:: --allow-network

   Ask helpers to give this initiator's exec-mode jobs network access. Only
   helpers started with :option:`corefarm-helper --allow-network` grant it;
   elsewhere jobs stay isolated. For single commands, use
   :envvar:`COREFARM_ALLOW_NETWORK` instead. See :ref:`network-isolation`.

.. option:: --toolchain-match MODE

   How a helper's GCC must agree with the initiator's for compile mode:
   ``version`` (default; same target, ``-dumpfullversion`` and ``--version``
   line) or ``exact`` (also the same driver and ``cc1`` binaries, which only
   holds for the same installation on the same host OS). See
   :ref:`toolchain-matching`.

.. option:: --config FILE

   Read the ``[daemon]`` section of this file instead of the default
   configuration file. Options on the command line override it. See
   :doc:`config-file`.

.. option:: -h, --help

   Show usage.

.. option:: -V, --version

   Show the version.

``gen-certs``
-------------

.. code-block:: text

   corefarmd gen-certs DIR

Same as :ref:`corefarm certs init DIR <certs-command>`: creates a farm CA
and certificates for helpers and initiators in ``DIR``: ``ca.pem``,
``ca.key``, ``helper.pem``, ``helper.key``, ``initiator.pem``,
``initiator.key``, plus ``issued/`` with a copy of each certificate.
Refuses to overwrite existing files. The coordinator uses the helper
certificate, so the same files cover a coordinator too. Use ``corefarm certs
issue`` for more certificates. See :doc:`../security`.

Behaviour
---------

* At startup ``corefarmd`` probes all ``--helper`` helpers in parallel and
  logs what each reports (platform, sandbox support, slots). Unreachable
  helpers are probed again in the background, so helpers can start after the
  daemon.
* Helpers from the coordinator are described by the coordinator, and are
  added, resized and removed as it reports changes:

  .. code-block:: text

     [corefarmd] connected to coordinator coord:7690
     [corefarmd] helper build1 (10.0.0.11:7700): linux/x86_64, sandbox: yes, 32 slots (from coordinator)
     [corefarmd] helper ws-bob (10.0.0.22:7700): 2 slots
     [corefarmd] helper 10.0.0.23:7700: no longer offered by the coordinator

  Jobs already running on a helper that is no longer offered finish
  normally.
* A helper from the coordinator that runs on the same machine is not used:
  the local slots already use its cores. ``corefarmd`` knows it by the host
  name or by its address. With ``--local-slots 0`` it is used, and so is a
  helper given with :option:`--helper`.
* A helper that fails during a job is skipped for 30 seconds. So is a helper
  that rejects a job because it has paused itself (schedule, load, disabled
  in the coordinator).
* The coordinator's remote job limit (its *max remote jobs per initiator*,
  or the fair share while other initiators of the pool have work) limits how
  many jobs this daemon runs on helpers at once, static helpers included.
* Each job is reported with its start time, duration, where it ran, its slot
  number on that machine (the lane in the coordinator's timeline) and whether
  it succeeded. Jobs on local slots learn their exit code from the
  ``corefarm`` wrapper.
* Each job's outcome is logged on stderr, one line per job; see
  :ref:`log-format`.

.. _log-format:

Log format
----------

.. code-block:: text

   [corefarmd] local src/main.c 212ms
   [corefarmd] remote buildbox1:7700 exec src/parser.c 340ms (served 12 KiB)
   [corefarmd] remote buildbox2:7700 compile src/lexer.c 298ms
   [corefarmd] cached src/util.c
   [corefarmd] fallback src/gen.c: <reason>

``served`` is the amount of file content this daemon sent to the helper for
the job. It is large for the first job on a fresh helper (the toolchain), and
small afterwards (only changed sources). ``cached`` jobs were answered from
the :doc:`result cache <../cache>` without asking for a slot.

Choosing slot counts
--------------------

* ``--local-slots``: your CPU count is a good default. Lower it if you want
  your machine to stay responsive while building, or if preprocessing (compile
  mode) and applying results should have spare CPU.
* ``--helper ...=SLOTS``: the helper's core count. Initiators with static
  helper lists don't coordinate; the helper queues jobs beyond its own
  ``--slots``. With a coordinator, slot counts come from the helpers
  themselves, and *max helper slots per initiator* keeps one build from
  taking the whole farm.
* ``make -j``: about the sum of all slots. Higher values just make jobs wait
  in ``corefarmd``; that's harmless.
