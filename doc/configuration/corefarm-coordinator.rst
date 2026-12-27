corefarm-coordinator
====================

.. program:: corefarm-coordinator

The coordinator. Optional; run one per farm. It gives you one place to see
and steer the farm:

* **Helper discovery.** Helpers register with the coordinator
  (:option:`corefarm-helper --coordinator`), and initiators get the list of
  usable helpers from it (:option:`corefarmd --coordinator`) instead of a
  static ``--helper`` list. Helpers that join, leave or pause are picked up
  within seconds.
* **Runtime control.** Enable or disable helpers and change how many slots
  they donate, without restarting anything.
* **Farm-wide limits.** Cap the helper slots one initiator may use, and keep
  busy or low-memory helpers out of the pool.
* **Build monitor.** Initiators report every finished job; the web UI shows
  builds, recent jobs and where they ran.

Jobs never pass through the coordinator: initiators still connect to helpers
directly. If the coordinator is down, initiators keep using the helpers they
already know, and helpers keep serving jobs.

.. code-block:: text

   corefarm-coordinator [OPTIONS]
   corefarm-coordinator service install | uninstall | start | stop     (Windows)

Options
-------

.. option:: --listen ADDR

   TCP address for helpers and initiators. Default: ``0.0.0.0:7690``. Use
   :option:`--tls` on any network you don't fully trust.

.. option:: --ui ADDR

   Address of the web UI and its JSON API. Default: ``127.0.0.1:7680``
   (loopback only). The UI has no login: anyone who can reach it can change
   settings. Keep it on loopback and use an SSH tunnel, or put it behind a
   reverse proxy with authentication. See :ref:`coordinator-security`.

.. option:: --tls DIR

   Require mutual TLS on :option:`--listen`, with ``DIR/ca.pem``,
   ``DIR/helper.pem`` and ``DIR/helper.key``. The coordinator uses the helper
   certificate, so it runs fine on a helper machine with the same
   certificate directory. Helpers and initiators then connect with their own
   ``--tls`` certificates. See :doc:`../security`.

.. option:: --state FILE

   Where settings made in the UI are kept, so they survive restarts. Default:
   ``$XDG_STATE_HOME/corefarm/coordinator.json``, else
   ``~/.local/state/corefarm/coordinator.json`` (Windows:
   ``%LOCALAPPDATA%\corefarm\coordinator.json``). See :ref:`state-file`.

.. option:: --config FILE

   Read the ``[coordinator]`` section of this file instead of the default
   configuration file. Options on the command line override it. See
   :doc:`config-file`.

.. option:: --service

   Run under the Windows service manager; set by ``service install``. The
   ``service`` subcommands work as for the helper (see
   :ref:`helper-windows-service`): the service is called
   ``corefarm-coordinator`` and logs to
   ``C:\ProgramData\corefarm\log\corefarm-coordinator.log``. On Linux,
   use the systemd unit (:doc:`services`).

.. option:: -h, --help

   Show usage.

.. option:: -V, --version

   Show the version.

Startup
-------

.. code-block:: text

   [coordinator] listening on 0.0.0.0:7690 (tls: yes), web UI on http://127.0.0.1:7680/ (state: /var/lib/corefarm/coordinator.json)

It warns when :option:`--listen` isn't on loopback and TLS is off, and when
the UI isn't on loopback. Then it logs helpers and initiators as they come
and go, and every change made in the UI:

.. code-block:: text

   [coordinator] helper build1 at 10.0.0.11:7700: linux/x86_64, sandbox: yes, slots: 32
   [coordinator] initiator alice@ws-alice connected from 10.0.0.21
   [coordinator] helper ws-bob: disabled, slots: own setting

Connecting helpers and initiators
---------------------------------

.. code-block:: console

   $ corefarm-helper --listen 0.0.0.0:7700 --coordinator coord:7690
   $ corefarmd --coordinator coord:7690

* **Helpers** register under a name (:option:`corefarm-helper --name`,
  default: the host name) and report their state every 2 seconds: slots,
  running jobs, load and free memory, and whether they currently take jobs.
  Names must be unique in a farm, because the coordinator keeps settings by
  name. A helper that registers under a name an online helper at another
  address already uses is rejected.
* **The helper's address** is the IP address the coordinator sees the
  connection come from, plus the helper's listen port. If initiators must
  use another address (NAT, several network interfaces), set
  :option:`corefarm-helper --advertise`.
* **Initiators** register as ``user@host``, poll the list of usable helpers
  every 2 seconds and send their finished jobs along.
* A helper that hasn't reported for 15 seconds counts as offline.
  Disconnected helpers and initiators reconnect every 5 seconds.
* With :option:`--tls`, helpers and initiators must use ``--tls`` too, and
  vice versa; TLS settings must match across the farm.
* Helpers and initiators of a different protocol version are rejected, so
  upgrade the coordinator together with the rest of the farm.

An initiator can combine the coordinator with static ``--helper`` entries.
If both list the same address, the static entry (and its slot count) wins.

Web UI
------

Open ``http://127.0.0.1:7680/`` on the coordinator machine, or tunnel it to
your own machine:

.. code-block:: console

   $ ssh -L 7680:127.0.0.1:7680 coord
   $ xdg-open http://127.0.0.1:7680/

The page refreshes every 2 seconds and has five sections.

Helpers
   Every helper with its address, platform, sandbox support, status, busy
   slots, load per CPU, free memory and jobs done. Two controls per helper:

   * **Donated slots** overrides the helper's own ``--slots``. Leave it empty
     to use the helper's own setting. The helper applies a new value within
     seconds; running jobs above a lower limit finish normally.
   * **Enabled** switches the helper off and on. A disabled helper finishes
     its running jobs and takes no new ones.

Farm settings
   Limits for the whole farm; see :ref:`farm-settings`.

Builds
   Jobs of one initiator, grouped into builds: a pause of more than 30
   seconds between jobs starts a new build. Shows how many jobs ran remotely,
   locally, from the :doc:`result cache <../cache>` and as fallbacks, the sum
   of job times and the file content served to helpers.

Recent jobs
   The latest jobs of all initiators: where each ran, or why it fell back.

Initiators
   Connected and recently seen daemons, with their job counts.

The status column tells why a helper isn't used:

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Status
     - Meaning
   * - ``available``
     - Offered to initiators.
   * - ``offline``
     - Not connected, or no report for 15 seconds.
   * - ``starting``
     - Connected, first report pending.
   * - ``disabled``
     - Switched off in the UI.
   * - ``paused: <reason>``
     - The helper pauses itself: ``outside the schedule``
       (:option:`corefarm-helper --schedule`) or ``machine busy``
       (:option:`corefarm-helper --max-load`).
   * - ``no slots``
     - Donated slots set to 0.
   * - ``busy (load X > Y)``
     - Above the farm's *max load per CPU*.
   * - ``low memory (X MB < Y MB)``
     - Below the farm's *min free memory*.
   * - ``never seen since start``
     - Settings are stored for this name, but the helper hasn't connected
       since the coordinator started.

Builds and jobs are kept in memory only (the latest 200 builds and 500
jobs); they start empty after a restart. Settings are kept in the
:ref:`state file <state-file>`.

.. _farm-settings:

Farm settings
-------------

All three are off (no limit) by default.

.. list-table::
   :header-rows: 1
   :widths: 30 22 48

   * - In the UI
     - JSON key
     - Meaning
   * - Max remote jobs per initiator
     - ``max_remote_per_initiator``
     - Most jobs one ``corefarmd`` runs on helpers at once, counting static
       helpers too. Keeps one large build from taking the whole farm. Local
       slots are not limited.
   * - Max load per CPU on helpers
     - ``max_load``
     - Helpers whose one-minute load average per CPU, not counting their own
       corefarm jobs, is above this value aren't offered. For example
       ``0.5``: keep away from machines that are half busy with other work.
   * - Min free memory on helpers (MB)
     - ``min_free_mem_mb``
     - Helpers with less available memory aren't offered. Only Linux helpers
       report their memory; others are never excluded by this setting.

These settings only decide which helpers the coordinator *offers*. A helper
can enforce its own limits regardless of the coordinator with
:option:`corefarm-helper --schedule` and :option:`corefarm-helper --max-load`.

.. _coordinator-api:

JSON API
--------

The UI uses a small JSON API on the same address, which you can use for
scripts and monitoring. Every ``POST`` must carry the header
``X-Corefarm: 1``; requests without it are refused with ``403``. Errors come
back as ``{"error": "..."}`` with status ``400`` (bad request body), ``403``,
``404`` (unknown path or helper) or ``405`` (wrong method).

``GET /api/state``
~~~~~~~~~~~~~~~~~~

Everything the UI shows:

.. code-block:: console

   $ curl -s http://127.0.0.1:7680/api/state | jq '.totals'
   {
     "helpers_online": 5,
     "slots_offered": 76,
     "running": 12,
     "jobs": 4812,
     "cached": 1204,
     "remote": 3101
   }

Top-level keys: ``version``, ``totals``, ``settings`` (the farm settings),
``helpers``, ``initiators``, ``builds`` (newest first) and ``jobs`` (the
latest 100, newest first). Each helper looks like this:

.. code-block:: json

   {
     "name": "build1",
     "addr": "10.0.0.11:7700",
     "online": true,
     "platform": "linux/x86_64",
     "sandbox": true,
     "own_slots": 32,
     "slots": 32,
     "running": 7,
     "load": 0.04,
     "free_mem_mb": 51234,
     "accepting": true,
     "offered": true,
     "status": "available",
     "settings": { "enabled": true, "slots": null },
     "jobs_done": 1730
   }

``own_slots`` is the helper's ``--slots``, ``slots`` what it currently
donates. Timestamps in ``builds`` and ``jobs`` are seconds since the Unix
epoch.

``POST /api/helpers/{name}``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Changes one helper's settings. Both keys are optional; keys you leave out
keep their value. ``"slots": null`` removes the override, so the helper uses
its own ``--slots`` again. Unknown keys are refused. The answer is the
helper's new settings.

.. code-block:: console

   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"enabled": false}' \
       http://127.0.0.1:7680/api/helpers/ws-bob
   {"enabled":false,"slots":null}
   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"enabled": true, "slots": 2}' \
       http://127.0.0.1:7680/api/helpers/ws-bob
   {"enabled":true,"slots":2}
   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"slots": null}' \
       http://127.0.0.1:7680/api/helpers/ws-bob
   {"enabled":true,"slots":null}

The name is the helper's registered name (URL-encode special characters).
Helpers that are currently connected, or have stored settings, can be
changed.

``POST /api/settings``
~~~~~~~~~~~~~~~~~~~~~~

Changes the farm settings. Keys you leave out keep their value; ``null``
removes a limit. Unknown keys are rejected, and values must be positive.
The answer is the new settings. Older state files that use the key
``max_cores_per_build`` are still read.

.. code-block:: console

   $ curl -s -X POST -H 'X-Corefarm: 1' \
       -d '{"max_remote_per_initiator": 32, "max_load": 0.5, "min_free_mem_mb": 2048}' \
       http://127.0.0.1:7680/api/settings
   {"max_remote_per_initiator":32,"max_load":0.5,"min_free_mem_mb":2048}
   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"max_load": null}' http://127.0.0.1:7680/api/settings
   {"max_remote_per_initiator":32,"max_load":null,"min_free_mem_mb":2048}

.. _state-file:

State file
----------

Settings made in the UI or through the API are written to the
:option:`--state` file right away (atomically, through a temporary file next
to it). The directory is created if needed. Builds and jobs are not stored.

.. code-block:: json

   {
     "settings": {
       "max_remote_per_initiator": 32,
       "max_load": 0.5,
       "min_free_mem_mb": null
     },
     "helpers": {
       "ws-bob": { "enabled": false, "slots": null },
       "build3": { "enabled": true, "slots": 8 }
     }
   }

Helpers with default settings (enabled, own slots) are not listed. You can
edit the file while the coordinator is stopped; it refuses to start if the
file isn't valid JSON.

.. _coordinator-security:

Security
--------

* :option:`--listen` without :option:`--tls` lets anyone who can reach the
  port register a helper (and so receive jobs from initiators) or read the
  list of helpers. Use TLS on any network you don't fully trust.
* The UI and API have no login and listen on loopback by default. ``POST``
  requests need the ``X-Corefarm: 1`` header: browsers can't send a custom
  header to another site without the server's permission, which this server
  never gives, so a malicious web page can't change your settings through
  your browser.

See :doc:`../security`.
