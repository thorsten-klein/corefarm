corefarm-helper
===============

.. program:: corefarm-helper

The helper daemon. Run it on every machine that donates CPU cores, as a
dedicated unprivileged user.

.. code-block:: text

   corefarm-helper [OPTIONS]

Options
-------

.. option:: --listen ADDR

   TCP address to listen on. Default: ``127.0.0.1:7700`` (loopback only).
   Use ``0.0.0.0:7700`` to accept initiators from the network, together with
   :option:`--tls`.

.. option:: --slots N

   Jobs to run at once; further jobs queue. Default: the number of CPUs.
   This is how many cores the machine donates. Lower it on workstations whose
   users should not notice the farm. A coordinator can override it at
   runtime.

.. option:: --workdir DIR

   Scratch space for jobs, and the content cache (``DIR/cas``). Default:
   ``$TMPDIR/corefarm-helper``. Put it on a fast local disk. The content
   cache persists across restarts.

.. option:: --cache-size MB

   Size limit of the content cache. When the cache grows beyond it, the least
   recently used files are evicted (down to 80 %). Default: 10240 (10 GiB).
   A toolchain for one compiler version needs about 100–300 MB.

.. option:: --tls DIR

   Require mutual TLS, with ``DIR/ca.pem``, ``DIR/helper.pem`` and
   ``DIR/helper.key``. Plain connections are refused. The same certificate is
   used to connect to the coordinator. See :doc:`../security`.

.. option:: --timeout SECS

   Longest run time of one job. Longer jobs are killed. Default: 600.

.. option:: --no-sandbox

   Never run exec-mode jobs; accept compile-mode jobs only.

.. option:: --allow-network

   Let exec-mode jobs use this machine's network when their initiator asks
   for it (:option:`corefarmd --allow-network` or
   :envvar:`COREFARM_ALLOW_NETWORK`). Without this option, every job runs in
   its own network namespace with only loopback, whatever the initiator
   asks. See :ref:`network-isolation`.

.. option:: --coordinator ADDR

   Register with a :doc:`coordinator <corefarm-coordinator>` (``host:port``,
   usually port 7690), report the helper's state every 2 seconds and follow
   the settings made there (enabled, donated slots). Initiators using the
   coordinator then find this helper without a ``--helper`` entry. If the
   coordinator is unreachable, the helper keeps serving jobs with its own
   settings and retries every 5 seconds.

.. option:: --name NAME

   Name shown in the coordinator, and under which it keeps this helper's
   settings. Default: the host name. Must be unique in the farm.

.. option:: --advertise ADDR

   Address (``host:port``) initiators should use to reach this helper.
   Default: the IP address the coordinator sees the connection come from,
   with the port of :option:`--listen`. Set it when that address isn't
   reachable for initiators (NAT, several network interfaces).

.. option:: --schedule HH:MM-HH:MM

   Only take jobs in this daily time window, in local time (UTC on Windows).
   The end is exclusive; a window whose end is before its start wraps around
   midnight, for example ``18:00-08:00``. Repeatable: the helper takes jobs
   inside any of the windows. Replaces the ``schedule`` list from the
   configuration file. Default: always.

.. option:: --max-load X

   Pause while the machine's one-minute load average per CPU, not counting
   the helper's own jobs, is above ``X``, for example ``0.5``. This keeps the
   farm off workstations while their users are busy. Not available on
   Windows, where the load isn't known. Default: no limit.

.. option:: --config FILE

   Read the ``[helper]`` section of this file instead of the default
   configuration file. Options on the command line override it. See
   :doc:`config-file`.

.. option:: -h, --help

   Show usage.

.. option:: -V, --version

   Show the version.

Startup
-------

At startup the helper probes whether it can sandbox jobs (see
:ref:`sandbox-requirements`) and prints one summary line:

.. code-block:: text

   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, network: isolated, tls: yes)

``network`` is ``isolated`` by default and ``on request`` with
:option:`--allow-network`. It then logs one line per job:

.. code-block:: text

   [corefarm-helper] 10.0.0.5:50412 exec cc src/parser.c exit=0 outputs=3 network=isolated (files 41.3 MiB, fetched 0.1 MiB (0.0 MiB on the wire), blocks 0 fetched / 31 cached) 340ms
   [corefarm-helper] total since start: files 9120.4 MiB, fetched 212.9 MiB (71.0 MiB on the wire), blocks 230 fetched / 7105 cached
   [corefarm-helper] 10.0.0.7:41210 compile src/lexer.c exit=0 298ms

For exec jobs, ``files`` is the size of the files whose content the job
asked for, ``fetched`` what actually had to come from the initiator (the
rest came from the content cache, or was never read; see
:ref:`block-transfer`), and ``blocks`` counts blocks of large files. The
``total since start`` line adds up all exec jobs.

Pausing
-------

A helper stops taking new jobs while

* the current time is outside every :option:`--schedule` window,
* the load is above :option:`--max-load`,
* it is disabled in the coordinator, or the coordinator set its donated slots
  to 0.

The state is checked every 2 seconds and logged when it changes:

.. code-block:: text

   [corefarm-helper] paused: outside the schedule
   [corefarm-helper] paused: machine busy (load 0.93 per CPU > 0.5)
   [corefarm-helper] accepting jobs again

Running jobs always finish. New jobs are rejected with a ``paused: ...``
reason; initiators then run the job locally and skip the helper for 30
seconds. A coordinator stops offering a paused helper. Settings from the
coordinator are logged too:

.. code-block:: text

   [corefarm-helper] registered with coordinator coord:7690 as ws-bob
   [corefarm-helper] coordinator: enabled, slots: 2
   [corefarm-helper] coordinator: disabled, slots: 4 (own setting)

Disk usage
----------

* ``DIR/cas``: the content cache, bounded by :option:`--cache-size`. It holds
  small files whole and blocks of large files, both named by their hash.
* ``DIR/job-*``, ``DIR/sandbox-*``: one scratch directory per running job,
  removed afterwards.

Several initiators
------------------

A helper serves any number of initiators. It doesn't know about their slot
settings: when more jobs arrive than :option:`--slots` allows, they wait in
the helper. With a coordinator, initiators use the slot count the helper
reports, and the coordinator can limit how many slots each initiator uses. Files are cached by content, so initiators with the same
toolchain share cache entries.
