corefarm-helper
===============

.. program:: corefarm-helper

The helper daemon. Run it on every machine that donates CPU cores, as a
dedicated unprivileged user.

.. code-block:: text

   corefarm-helper [OPTIONS]
   corefarm-helper status | pause [--for DURATION] | resume
   corefarm-helper service install | uninstall | start | stop     (Windows)

The first form runs the helper. ``status``, ``pause`` and ``resume`` control
the helper running on the same machine (see :ref:`helper-local-control`);
``service`` manages the Windows service (see :ref:`helper-windows-service`).

Options
-------

.. option:: --listen ADDR

   TCP address to listen on. Default: ``127.0.0.1:7700`` (loopback only).
   Use ``0.0.0.0:7700`` to accept initiators from the network, together with
   :option:`--tls`.

.. option:: --slots N

   Jobs to run at once; further jobs queue. Default: the number of CPUs
   minus 1, so one stays free for the users of the machine.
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

.. option:: --revoked FILE

   Refuse peers whose certificate is listed in ``FILE`` (see
   :ref:`revoke-certs`). Default: ``revoked.txt`` in the :option:`--tls`
   directory; a missing file means nothing is revoked. Read again whenever
   it changes, so no restart is needed.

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

.. option:: --coordinator ADDR[,ADDR...]

   Register with a :doc:`coordinator <corefarm-coordinator>` (``host:port``,
   usually port 7690), report the helper's state every 2 seconds and follow
   the settings made there (enabled, donated slots). Initiators using the
   coordinator then find this helper without a ``--helper`` entry. If the
   coordinator is unreachable, the helper keeps serving jobs with the last
   settings and retries every 5 seconds.

   Several coordinators (comma-separated, or the option repeated) are tried
   in order; the first that answers is used, and the first one is tried
   again every 60 seconds while a later one is in use. See
   :ref:`coordinator-failover`.

.. option:: --pool NAME[,NAME...]

   The pools this helper belongs to. Default: ``default``. The coordinator
   offers a helper only to initiators of these pools, for example to keep
   a group of large machines for one team. Pools set in the coordinator's UI
   override it. See :ref:`pools`.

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

.. option:: --control PATH

   Local control endpoint used by ``status``, ``pause`` and ``resume``.
   Default: ``control.sock`` in :option:`--workdir` (Windows:
   ``control.addr``). The systemd unit uses
   ``/run/corefarm-helper/control.sock``.

.. option:: --service

   Run under the Windows service manager. ``corefarm-helper service install``
   sets it; don't use it yourself.
.. option:: --clang-cl PATH

   ``clang-cl`` for MSVC compile jobs, or ``none`` to take none. Default:
   ``clang-cl`` from ``PATH``, else the newest ``clang-cl-NN`` (as Debian
   and Ubuntu install it). See :doc:`../examples/visual-studio`.

.. option:: --cl PATH

   ``cl.exe`` for MSVC compile jobs, or ``none``. Default: ``cl.exe`` from
   ``PATH`` on Windows (start the helper from a Developer Command Prompt);
   none elsewhere. It only gets jobs from initiators with the same
   ``cl.exe`` version and target architecture.

.. option:: --toolchain PATH

   A GCC driver for compile jobs, for example
   ``/opt/sdk-1.0/bin/arm-none-eabi-gcc``; repeatable, adds to ``[helper]
   toolchains``. GCC drivers on ``PATH`` are found without it. Jobs only use
   a toolchain of exactly their compiler's release, see
   :ref:`toolchain-matching`.

.. option:: --toolchain-dir DIR

   Search ``DIR/bin``, ``DIR/*/bin`` and ``DIR/*/*/bin`` for GCC drivers
   (``*-gcc``), for example a directory with unpacked SDKs; repeatable, adds
   to ``[helper] toolchain_dirs``.

.. option:: --list-toolchains

   Print the GCC toolchains the helper would offer (driver, version, target,
   ``--version`` line, path) and exit.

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
:ref:`sandbox-requirements`), which MSVC-compatible compilers and which GCC
toolchains it has, and
prints a summary:

.. code-block:: text

   [corefarm-helper] GCC toolchain: gcc 12.3.0 for x86_64-linux-gnu ((Ubuntu 12.3.0-1ubuntu1~22.04) 12.3.0, C/C++) at /usr/bin/gcc
   [corefarm-helper] GCC toolchain: arm-none-eabi-gcc 12.2.1 for arm-none-eabi ((Example SDK 1.0) 12.2.1 20221205, C/C++) at /opt/sdk-1.0/bin/arm-none-eabi-gcc
   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, network: isolated, tls: yes, msvc: clang-cl 17.0.6)

``msvc`` lists the MSVC-compatible compilers found, and is left out when there
are none.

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
  to 0,
* someone paused it on the machine with ``corefarm-helper pause`` (this wins
  over everything else, see below).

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

.. _helper-local-control:

Status, pause and resume
------------------------

The person working at a helper machine can see what the helper does and
take their cores back for a while, without a coordinator and without
network access:

.. code-block:: console

   $ /opt/corefarm/corefarm-helper status
   helper:      ws-bob (corefarm 0.1.0), listening on 0.0.0.0:7700, sandbox: yes
   state:       accepting jobs
   slots:       2 of 8 busy
   coordinator: coord:7690 (connected)
         12s  10.0.0.5:50412          exec cc src/parser.c
          3s  10.0.0.7:41210          compile src/lexer.c

   $ /opt/corefarm/corefarm-helper pause --for 2h
   paused for 2h00m
   ...
   state:       paused: local pause (2h00m left)

   $ /opt/corefarm/corefarm-helper resume
   resumed

``pause`` without ``--for`` lasts until ``resume`` or until the helper
restarts. ``--for`` takes a duration with units: ``90s``, ``30m``, ``2h``,
``1h30m``, ``1d``. Running jobs finish; new jobs are rejected and initiators
use other helpers or build locally. The coordinator shows the pause as the
helper's status. ``resume`` only ends the local pause: a schedule, load limit
or coordinator setting that pauses the helper still applies.

The commands find the helper through its control endpoint:

* **Linux, macOS**: a Unix socket, ``control.sock`` in the helper's work
  directory, with mode ``0600``. Only the helper's user and root can use it,
  so for the systemd service run ``sudo corefarm-helper status``.
* **Windows**: the helper listens on a random loopback port and writes the
  port and a random token to ``control.addr`` in its work directory. Only
  users who can read that file can control the helper.

The commands read the work directory from the same options and config file
as the helper (``--workdir``, ``--config``); pass ``--control PATH`` to name
the endpoint directly. If there is no endpoint there, they try the one of the
system service: ``/run/corefarm-helper/control.sock`` on Linux,
``C:\ProgramData\corefarm\helper\control.addr`` on Windows.

.. note::

   A tray icon for desktop helpers is not part of corefarm yet: the
   cross-platform tray libraries need a GUI toolkit (GTK on Linux), which
   doesn't fit the small, dependency-free binaries. Desktop users can bind
   ``corefarm-helper pause --for 1h`` and ``resume`` to a keyboard shortcut
   or launcher; ``status`` output is stable enough for scripts and status
   bar widgets.

.. _helper-windows-service:

Windows service
---------------

On Windows the helper runs as a service. From an elevated prompt:

.. code-block:: doscon

   > corefarm-helper service install -- --config C:\ProgramData\corefarm\config.toml
   > corefarm-helper service start

``service install`` registers the service ``corefarm-helper`` to start with
Windows as ``NT AUTHORITY\LocalService`` (few privileges; the helper runs
compilers for other machines) and to restart 10 seconds after a failure.
Everything after ``--`` is passed to the helper. Options:

``--manual``
   Don't start with Windows, only with ``service start``.
``--account local-service|network-service|local-system``
   The account the service runs as. Default: ``local-service``.

``service stop``, ``service start`` and ``service uninstall`` do what they
say. The service writes its log to
``C:\ProgramData\corefarm\log\corefarm-helper.log`` (the previous log is
kept as ``.log.old`` once it reaches 10 MB).

The release archive contains ``install-service.ps1``, which does all of this,
including the config file and directory permissions; see
:ref:`windows-service-install`.

Disk usage
----------

* ``DIR/cas``: the content cache, bounded by :option:`--cache-size`. It holds
  small files whole and blocks of large files, both named by their hash.
* ``DIR/job-*``, ``DIR/msvc-*``, ``DIR/sandbox-*``: one scratch directory per running job,
  removed afterwards.

Several initiators
------------------

A helper serves any number of initiators. It doesn't know about their slot
settings: when more jobs arrive than :option:`--slots` allows, they wait in
the helper. With a coordinator, initiators use the slot count the helper
reports, and the coordinator can limit how many slots each initiator uses. Files are cached by content, so initiators with the same
toolchain share cache entries.
