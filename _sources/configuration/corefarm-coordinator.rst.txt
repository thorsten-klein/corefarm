corefarm-coordinator
====================

.. program:: corefarm-coordinator

The coordinator. Optional; run one per farm (or a standby next to it, see
:ref:`coordinator-failover`). It gives you one place to see and steer the
farm:

* **Helper discovery.** Helpers register with the coordinator
  (:option:`corefarm-helper --coordinator`), and initiators get the list of
  usable helpers from it (:option:`corefarmd --coordinator`) instead of a
  static ``--helper`` list. Helpers that join, leave or pause are picked up
  within seconds.
* **Runtime control.** Enable or disable helpers, change how many slots
  they donate and which pool they belong to, without restarting anything.
* **Pools and fair share.** A helper can be in several pools, an initiator
  uses one and only gets helpers of it. Initiators that build at the same
  time share the slots by priority.
* **Farm-wide limits.** Cap the helper slots one initiator may use, and keep
  busy or low-memory helpers out of the pool.
* **Build monitor.** Initiators report every finished job. The web UI shows
  builds with a live timeline of every slot and their jobs, farm utilization
  over time, time saved and the most common fallback reasons. History is
  kept on disk and can be downloaded as JSON.
* **Login and audit log.** Optional users with admin and viewer roles, API
  tokens for scripts, and a record of every change.
* **Autoscaling hooks.** Run your own commands to add helpers when demand
  exceeds the farm, and to remove idle ones.
* **Automatic updates.** Helpers and initiator daemons download newer builds
  from the coordinator and restart themselves when idle; see :doc:`../updates`.

Jobs never pass through the coordinator: initiators still connect to helpers
directly. If the coordinator is down, initiators keep using the helpers they
already know, and helpers keep serving jobs.

.. code-block:: text

   corefarm-coordinator [OPTIONS]
   corefarm-coordinator service install | uninstall | start | stop     (Windows)
   corefarm-coordinator hash-password
   corefarm-coordinator gen-token NAME [admin|viewer]
   corefarm-coordinator update add FILE [--version VERSION] [--target TRIPLE] | list

Options
-------

.. option:: --listen ADDR

   TCP address for helpers and initiators. Default: ``0.0.0.0:7690``. Use
   :option:`--tls` on any network you don't fully trust.

.. option:: --ui ADDR

   Address of the web UI and its JSON API. Default: ``127.0.0.1:7680``
   (loopback only). Without :option:`--users`, the UI has no login: anyone
   who can reach it can change settings. Keep it on loopback and use an SSH
   tunnel, put it behind a reverse proxy with authentication, or use
   :option:`--users`. See :ref:`coordinator-security`.

.. option:: --advertise HOST:PORT

   Address of this coordinator for other machines. It goes into the
   :ref:`join codes <join-codes>` made in the web UI. Default: this machine's
   IP address and the port of :option:`--listen`.

.. option:: --users FILE

   Require a login for the UI and the API. ``FILE`` lists users and API
   tokens; see :ref:`coordinator-login`. The coordinator refuses to start if
   the file is missing or invalid.

.. option:: --tls DIR

   Require mutual TLS on :option:`--listen`, with ``DIR/ca.pem``,
   ``DIR/helper.pem`` and ``DIR/helper.key``. The coordinator uses the helper
   certificate, so it runs fine on a helper machine with the same
   certificate directory. Helpers and initiators then connect with their own
   ``--tls`` certificates. See :doc:`../security`.

.. option:: --revoked FILE

   Refuse peers whose certificate is listed in ``FILE`` (see
   :ref:`revoke-certs`). Default: ``revoked.txt`` in the :option:`--tls`
   directory; a missing file means nothing is revoked. Read again whenever
   it changes, so no restart is needed.

.. option:: --state FILE

   Where settings made in the UI are kept, so they survive restarts. Default:
   ``$XDG_STATE_HOME/corefarm/coordinator.json``, else
   ``~/.local/state/corefarm/coordinator.json`` (Windows:
   ``%LOCALAPPDATA%\corefarm\coordinator.json``). The build history,
   utilization samples and the audit log are kept next to it. See
   :ref:`state-file` and :ref:`history`.

.. option:: --scale-up CMD

   Run ``CMD`` when the demand of a pool exceeds its offered slots. See
   :ref:`autoscale`.

.. option:: --scale-down CMD

   Run ``CMD`` for a helper that has been idle. See :ref:`autoscale`.

.. option:: --update-dir DIR

   Builds offered to helpers and initiators for :doc:`automatic updates
   <../updates>`. Default: ``updates`` next to the :option:`--state` file.
   A leading ``~`` is your home directory.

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

``hash-password``
   Reads a password (one line) from stdin and prints its hash for the users
   file. ``read -rs pw && echo "$pw" | corefarm-coordinator hash-password``
   keeps it off the screen and out of the shell history.

``gen-token NAME [admin|viewer]``
   Prints a new random API token and the ``[[token]]`` entry to add to the
   users file. The role defaults to ``viewer``. Only the token's hash is in
   the entry: keep the token itself where the script can read it.

``update add FILE`` / ``update list``
   Offers a release archive or a single program to helpers and initiators,
   and lists what is offered. See :ref:`publishing-updates`.

Startup
-------

.. code-block:: text

   [coordinator] listening on 0.0.0.0:7690 (tls: yes), web UI on http://127.0.0.1:7680/ (state: /var/lib/corefarm/coordinator.json, login: yes)

It warns when :option:`--listen` isn't on loopback and TLS is off, and when
the UI isn't on loopback and there is no login. Then it logs helpers and
initiators as they come and go, and every change made in the UI:

.. code-block:: text

   [coordinator] helper build1 at 10.0.0.11:7700: linux/x86_64, sandbox: yes, slots: 32, pool: default
   [coordinator] initiator alice@ws-alice connected from 10.0.0.21 (pool: default, priority: 1)
   [coordinator] helper ws-bob: disabled, slots: own setting, pool: own setting (by alice)

Connecting helpers and initiators
---------------------------------

.. code-block:: console

   $ /opt/corefarm/corefarm-helper --listen 0.0.0.0:7700 --coordinator coord:7690
   $ /opt/corefarm/corefarmd --coordinator coord:7690

* **Helpers** register under a name (:option:`corefarm-helper --name`,
  default: the host name) and a pool (:option:`corefarm-helper --pool`), and
  report their state every 2 seconds: slots, running jobs, load and free
  memory, and whether they currently take jobs. Names must be unique in a
  farm, because the coordinator keeps settings by name. A helper that
  registers under a name an online helper at another address already uses is
  rejected.
* **The helper's address** is the IP address the coordinator sees the
  connection come from, plus the helper's listen port. If initiators must
  use another address (NAT, several network interfaces), set
  :option:`corefarm-helper --advertise`.
* **Initiators** register as ``user@host`` with their pool, priority and
  number of local slots. Every 2 seconds they send their finished jobs and
  their *demand* (jobs running on helpers plus jobs waiting for a slot or
  running locally only because no helper could take them), and get back the
  usable helpers of their pool and their current remote job limit.
* A helper that hasn't reported for 15 seconds counts as offline.
  Disconnected helpers and initiators reconnect every 5 seconds.
* With :option:`--tls`, helpers and initiators must use ``--tls`` too, and
  vice versa; TLS settings must match across the farm.
* Helpers and initiators of a different protocol version are rejected, so
  upgrade the coordinator together with the rest of the farm.

An initiator can combine the coordinator with static ``--helper`` entries.
If both list the same address, the static entry (and its slot count) wins.
Static helpers don't belong to a pool.

Web UI
------

Open ``http://127.0.0.1:7680/`` on the coordinator machine, or tunnel it to
your own machine:

.. code-block:: console

   $ ssh -L 7680:127.0.0.1:7680 coord
   $ xdg-open http://127.0.0.1:7680/

The page refreshes every 2 seconds (statistics every 10 seconds). With
:option:`--users`, it first asks you to sign in; viewers see everything but
can't change anything.

Overview
   Initiators and helpers online, cores in the farm (the slots the helpers
   offer), running jobs, queued jobs, jobs finished, jobs run on helpers,
   cache hit rate and the estimated time saved over the history. Click a tile
   for details.

   *Jobs running* lists the jobs that run on helpers now. An admin can stop
   them. The helper ends all programs of the job within seconds, and the
   initiator runs the job itself, so the build does not fail. Helpers of older
   versions don't list their jobs.

Farm utilization
   Cores in the farm, jobs running on helpers and demand (jobs running
   and queued) over the last day, sampled every 10 seconds, with the average use of the cores.

Machines
   One card per machine: its roles, status, busy slots, CPU load of other
   programs in percent (100 %: as much work as the CPUs can do), free memory,
   own jobs, version and comment. An initiator belongs to the machine in its
   name, ``user@machine``. Click a card for the
   :ref:`machine dialog <machine-dialog>`.

   **List** shows the machines as a table. Click a column title to sort. Type
   below it to filter: text finds parts, ``>5`` and ``<5`` compare numbers.
   Click a name for the machine dialog. *Columns* chooses the columns. A hidden
   column does not filter. The browser remembers the view and the columns.

   The coordinator also tries to connect to each helper's port. If it can't,
   the machine shows **not reachable**. Its dialog has a button with the
   commands that open the port on Linux, in WSL or on Windows. It is only a
   warning: the helper is still offered, as initiators in another network may
   reach it. The check can't see a firewall on the coordinator's own machine.

Settings
   The button at the top right. *Farm*: limits for all machines, see
   :ref:`farm-settings`. *Upgrade*: see :ref:`web-upgrade`. *Audit log*: who
   changed what, and when; see :ref:`audit-log`. *Account*: change your
   password and sign out.

Builds
   Jobs of one initiator, grouped into builds: a job that starts more than
   30 seconds after the previous one ended starts a new build. Shows wall
   time, how many jobs ran remotely, locally, from the
   :doc:`result cache <../cache>`, as fallbacks and how many failed, the sum
   of job times, the estimated time saved and the file content served to
   helpers. Click a build to see its timeline. *Download JSON* saves all
   builds in the history with their jobs.
   Sort and filter it like the list of machines. Times and sizes can have a unit:
   ``>2 min``, ``<10 MiB``. The table has the newest 200 builds, 20 on each page.
   *Columns* works as for the machines. Click a build for all its values.

   **Clear** deletes all builds and their jobs, also from the disk. The job
   counters and the fallback reasons start again. Settings, charts and the
   audit log stay. You need the ``admin`` role.

Build timeline
   A dialog. On top are all values from the row of the build. Below is one lane
   per slot that ran a job of the build: the initiator's local slots first, then
   each helper's slots, then cache hits. Bars are
   colored by outcome (remote, local, cached, fallback, failed); hover over
   a bar for the job, where it ran, its duration and the fallback reason.
   A build that is still running updates live.

   Open *Jobs* below it for a table: where each job ran, or why it fell back.
   Failed jobs come first, then fallbacks, then the slowest. It shows at most 200
   jobs; the JSON download has all.

   Click a job, here or in the timeline, for all its details. For a job that was
   given to a helper, they include the full command with its directory. In compile mode, the command has no ``-I`` and ``-D``
   options: the source is preprocessed already. Local jobs and cache hits have no
   command.

   Everybody who can open the web UI can read the commands. The coordinator keeps the
   newest 64 MB of them in memory. They are not saved, so they are gone after a restart.

   *Download JSON* saves the build and all its jobs that are still in the
   history, for your own analysis. ``started_ms`` is the start in milliseconds since
   the Unix epoch, ``millis`` is how long a job ran.

Top fallback reasons
   The most common reasons jobs fell back to local runs, over the history.
   **Clear** starts to count again, for example after a fix. The builds and jobs
   stay in the history. You need the ``admin`` role.

The status of a machine. A helper that is online but takes no jobs shows why:

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Status
     - Meaning
   * - ``online``
     - The machine is connected. A helper takes jobs from initiators of its pool.
       In the API, the ``status`` of such a helper is ``available``.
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
     - Above the helper's or the farm's *max CPU load*.
   * - ``low memory (X MB < Y MB)``
     - Below the helper's or the farm's *min free memory*.
   * - ``never seen since start``
     - Settings are stored for this name, but the helper hasn't connected
       since the coordinator started.

.. _machine-dialog:

Machine dialog
--------------

It shows charts of the last hour: farm jobs, CPU load, free memory, and the
machine's own jobs on helpers and waiting. Move the mouse over a chart for the
values. The charts start again when the coordinator restarts. Only Linux
helpers report their memory.

Above the charts are the processor, its cores, frequency and cache, the memory, the
system and the model of the machine. The machine tells them when it connects, as far
as it knows them. For example, a virtual machine often doesn't know the highest
frequency. An older corefarm tells nothing.

It also shows the version of the helper and the initiator. If there is a newer one,
admins can :ref:`upgrade <upgrade-button>` them here.

Admins can change these settings. Each field shows the value in use, with the
default below it: the machine's own setting or the farm's. To go back to the
default, click *Reset* and save. The allowed range is shown as well. Move the
mouse over a setting to see what it does. *Save* also closes the dialog.

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Setting
     - Meaning
   * - Comment
     - Free text, for example where the machine is. One line with at most 200
       characters. Everybody who can sign in sees it.
   * - Helper
     - Check box. Off: the machine finishes its running jobs and takes no new
       ones.
   * - Donated cores
     - Instead of the helper's ``--slots``. It works within seconds. Running
       jobs above a lower limit finish normally.
   * - Max CPU load, min free memory
     - Instead of the farm's limits.
   * - Initiator
     - Check box. Off: the machine gets no helpers from the coordinator and
       runs its builds itself.
   * - Max jobs on helpers
     - Instead of the farm's limit.
   * - Priority
     - Instead of the initiator's ``--priority``; see :ref:`fair-share`.
   * - Pools (helper), pool (initiator)
     - Instead of the ``--pool`` of the helper or initiator. *+* or *Change*
       shows the pools to choose from, and *×* removes one; see :ref:`pools`.

*Add a machine* sets up both roles, so the check boxes work without a command on
the machine. A role that was not set up there shows the command for it. You need
it once: the coordinator can't start programs on other machines.

Machines that joined with a code stay in the list while they are offline.

*Remove from the farm* removes a machine and its settings, also while it is
connected. Running jobs finish. The machine is then banned: the coordinator
refuses it, also after a restart. To let it back in, click *Allow again* below
*Banned machines* in *Settings*, *Machines*, or join it with a new code. That tab
also lists all machines, each with a button to remove it.

The ban only goes by the name of the machine, so it is no protection against somebody
who picks another name. It works for this coordinator only: a standby has its own
list. corefarm stays installed on the machine.

.. _farm-settings:

Farm settings
-------------

All three are 0 by default, which means no limit. They are in *Settings*, *Farm*. A
machine can have its own values. There, 0 means no limit, even if the farm has one.

.. list-table::
   :header-rows: 1
   :widths: 30 22 48

   * - In the UI
     - JSON key
     - Meaning
   * - Max remote jobs per initiator
     - ``max_remote_per_initiator``
     - Most jobs one ``corefarmd`` runs on helpers at once, counting static
       helpers too. An upper bound on top of the :ref:`fair share
       <fair-share>`. Local slots are not limited.
   * - Max CPU load on helpers, in %
     - ``max_load``
     - Helpers whose one-minute load average per CPU, not counting their own
       corefarm jobs, is above this value aren't offered. For example 50 %
       (``0.5`` in the API): keep away from machines that are half busy with other work.
   * - Min free memory on helpers (MB)
     - ``min_free_mem_mb``
     - Helpers with less available memory aren't offered. Only Linux helpers
       report their memory; others are never excluded by this setting.

These settings only decide which helpers the coordinator *offers*. A helper
can enforce its own limits regardless of the coordinator with
:option:`corefarm-helper --schedule` and :option:`corefarm-helper --max-load`.

.. _pools:

Pools
-----

An initiator uses one pool, a helper can be in several. Both use ``default``
unless set otherwise. The coordinator offers an initiator only the helpers of
its pool. Use pools to keep machines apart, for example big build servers
for the release team, or helpers of one site for initiators of that site:

.. code-block:: console

   $ /opt/corefarm/corefarm-helper --coordinator coord:7690 --pool release
   $ /opt/corefarm/corefarm-helper --coordinator coord:7690 --pool release,default
   $ /opt/corefarm/corefarmd --coordinator coord:7690 --pool release

The second helper works for both pools.

*Settings*, *Pools* shows all pools. There you add and rename pools and remove
those that nobody uses. Click a pool to add or remove its helpers and
initiators. An initiator has only one pool, so adding it to a pool replaces its
old one; the UI asks first. A machine without another pool goes back to
``default``.

A pool from a ``--pool`` option is in the list while a machine uses it. A rename
keeps all machines in the pool, but does not change their ``--pool`` option. The
pool ``default`` can't be renamed or removed.

The pools of a machine can also be changed in the UI (or the
API) at runtime; that overrides its own setting and is kept in the state
file. Pool names use letters, digits, ``.``, ``_`` and ``-``.

Builds prefer helpers with their own system without any pool. To use *only*
those, put the Windows helpers and Windows initiators into a pool of their own,
for example ``windows``.

.. _fair-share:

Fair share and priorities
-------------------------

While only one initiator of a pool has work, it may use all of the pool's
slots (up to *max remote jobs per initiator*). When several have work at
the same time, the coordinator shares the offered slots between them
in proportion to their priorities (:option:`corefarmd --priority`, default
1, or set in the UI):

* An initiator that wants fewer slots than its share gets what it wants;
  the rest is shared among the others the same way (weighted max-min
  fairness).
* Slots that nobody needs right now are added to every initiator's limit, so
  a build that is just starting can use idle helpers immediately instead of
  waiting for its next report.
* Initiators of different pools share the helpers that are in both pools. Who
  has other helpers uses those first.
* *Max remote jobs per initiator* bounds every limit.
* The limit only stops new jobs from going to helpers: when a second build
  starts, the first one gives up slots as its jobs finish, never by
  cancelling them.

For example, with 12 offered slots, initiator A with priority 3 and B with
priority 1, both with more jobs than that: A may run 9 jobs on helpers and
B 3. If B only has 2 jobs, A gets 10. The UI shows each initiator's current
limit; limits are recomputed every 2 seconds from the reported demand.

.. _history:

History and statistics
----------------------

Every reported job is appended to ``coordinator-jobs.jsonl`` next to the
:ref:`state file <state-file>` (for ``--state /var/lib/corefarm/x.json``:
``/var/lib/corefarm/x-jobs.jsonl``), so builds, timelines and statistics
survive a restart. Utilization samples go to ``coordinator-util.jsonl`` and
the audit log to ``coordinator-audit.jsonl``.

Each file is bounded: when it holds its maximum number of lines, it is
renamed to ``<name>.1`` (replacing an older one) and a new file starts.

.. list-table::
   :header-rows: 1
   :widths: 28 22 50

   * - File
     - Lines per file
     - Kept in memory
   * - ``*-jobs.jsonl``
     - ``history_jobs`` (50000)
     - the last ``history_jobs`` jobs, and up to 2000 builds
   * - ``*-util.jsonl``
     - 60480 (a week of samples)
     - the last day
   * - ``*-audit.jsonl``
     - 10000
     - the last 500 changes

A torn last line (after a crash) is skipped when reading back.

**Estimated time saved** for a build is how long its jobs would have taken
on the initiator's local slots alone, minus how long the build actually
took:

.. code-block:: text

   saved = max(0, sum of job durations / local slots - wall time)

where *local slots* is the initiator's ``--local-slots`` (at least 1) and
*wall time* runs from the first job's start to the last job's end. It is an
estimate: it assumes the local slots would have been kept busy, counts
cache hits as 0 seconds (so it leaves out what the cache saved) and counts a
fallback with the time of its failed remote attempt. Per initiator and in
total, it is the sum over the builds in the history.

**Utilization** is sampled every 10 seconds: jobs running on helpers, slots
offered, and demand. *Average use of the cores* in the UI is the mean of
running / offered over the samples shown.

.. _coordinator-login:

Login and roles
---------------

Without :option:`--users` everybody who can reach the UI is an admin. With
it, the UI and the API require a login. The users file is TOML:

.. code-block:: toml

   [[user]]
   name = "alice"
   role = "admin"        # may change settings
   password = "pbkdf2-sha256$600000$9c1e...$4f2a..."

   [[user]]
   name = "bob"
   role = "viewer"       # read only
   password = "pbkdf2-sha256$600000$77d0...$e019..."

   [[token]]
   name = "grafana"
   role = "viewer"
   sha256 = "5d3f..."

* Create password hashes with ``corefarm-coordinator hash-password`` and
  token entries with ``corefarm-coordinator gen-token NAME ROLE``.
  Plain-text passwords are refused.
* People sign in on ``/login``. The session lasts 12 hours, or until they
  sign out; sessions are kept in memory and end when the coordinator
  restarts.
* Scripts send a token: ``curl -H "Authorization: Bearer $TOKEN" ...``.
  Requests with a token don't need the ``X-Corefarm`` header.
* Unauthenticated API requests get ``401``; a viewer's ``POST`` gets
  ``403``.
* Everybody can change their own password in the web UI, if the coordinator
  may write the file and its directory. New passwords need at least 8
  characters. Other sessions of that user end.
* ``corefarm-coordinator set-password FILE [USER]`` sets a password from
  stdin. It adds the user as an admin if it is missing (default: ``admin``).
* The file is read at startup; restart the coordinator after changing it by
  hand.

.. _audit-log:

Audit log
---------

Every change made through the UI or the API (helper, initiator and farm
settings) is recorded with time, user and the change as sent. Autoscale
commands are recorded too (user ``autoscale``), with their result. Without
a login, the user is ``anonymous``. In the UI, a click on a column title sorts the
last 500 changes, the field below it filters them, and the search looks in all
columns. The log is also available as
``GET /api/audit`` and kept in ``coordinator-audit.jsonl``.

.. _autoscale:

Autoscaling hooks
-----------------

The coordinator can run your commands to grow and shrink the farm, for
example to start cloud VMs that run ``corefarm-helper --coordinator ...``
when builds queue up, and stop them when they are idle. corefarm doesn't
talk to any cloud itself; the commands do. See :doc:`../examples/cloud-bursting`.

.. code-block:: toml

   [coordinator]
   scale_up = "/usr/local/bin/corefarm-scale-up"
   scale_down = "/usr/local/bin/corefarm-scale-down"
   scale_up_after_secs = 60      # demand above offered for this long
   scale_down_idle_mins = 15     # helper idle for this long
   scale_interval_secs = 120     # least time between two commands

``scale_up``
   Runs when the demand of a pool (the sum of its initiators' running and
   waiting remote jobs) has stayed above the pool's offered slots for
   ``scale_up_after_secs``. Environment: ``COREFARM_ACTION=scale_up``,
   ``COREFARM_POOL``, ``COREFARM_WANTED_SLOTS`` (demand minus offered; slots
   that other pools use count as demand),
   ``COREFARM_DEMAND`` and ``COREFARM_OFFERED``. If demand stays high, it
   runs again after another full ``scale_up_after_secs``.

``scale_down``
   Runs for an online helper that has run no job for
   ``scale_down_idle_mins``, unless one of its pools is short of slots. Environment:
   ``COREFARM_ACTION=scale_down``, ``COREFARM_HELPER`` (name),
   ``COREFARM_HELPER_ADDR`` and ``COREFARM_POOL`` (all its pools, with
   commas). It runs once per idle
   period. It is offered *every* idle helper, including machines you didn't
   start through ``scale_up``: the command decides (for example by a name
   prefix or a cloud tag) which ones to stop.

Both run through ``sh -c`` (Windows: ``cmd /C``) as the coordinator's user,
with stdin closed. At most one command runs at a time, and two commands
start at least ``scale_interval_secs`` apart. A command should return
promptly (start the VM, don't wait for it to boot); while it runs, no other
scale command starts. Each run and its result (``ok`` or the exit status
and the first lines of stderr) are logged and recorded in the audit log.

.. _coordinator-failover:

Several coordinators (failover)
-------------------------------

Helpers and initiators accept a list of coordinators:

.. code-block:: console

   $ /opt/corefarm/corefarm-helper --coordinator coord1:7690,coord2:7690
   $ /opt/corefarm/corefarmd --coordinator coord1:7690 --coordinator coord2:7690

or ``coordinator = ["coord1:7690", "coord2:7690"]`` in the configuration
file. They connect to the first coordinator that answers, in the order
given. When it goes away, they move on to the next one within about 5
seconds. While on a later coordinator, they try the first one again every
60 seconds and go back to it when it answers. While no coordinator answers,
helpers keep serving with their last settings and initiators keep the last
helper list.

The coordinators **don't share any state**. Each has its own state file,
history and audit log, and a standby only knows the settings made on it.
To keep them alike, make settings that matter (disabled helpers, pools,
priorities, limits) on both, or copy the state file while both are stopped.
Builds reported to the standby only appear in its history. As long as every
helper and initiator lists the coordinators in the same order and can reach
the first one, they all end up on the same coordinator; a helper that can't
reach the first coordinator while initiators can is invisible to them until
the first coordinator is back.

.. _coordinator-api:

JSON API
--------

The UI uses a small JSON API on the same address, which you can use for
scripts and monitoring. With :option:`--users`, every request needs a
session cookie or ``Authorization: Bearer <token>``. Every ``POST`` with a
cookie (or without a login) must carry the header ``X-Corefarm: 1``;
requests without it are refused with ``403``. Errors come back as
``{"error": "..."}`` with status ``400`` (bad request body), ``401`` (not
signed in), ``403`` (header missing, or not an admin), ``404`` (unknown
path, helper, initiator or build) or ``405`` (wrong method).

.. list-table::
   :header-rows: 1
   :widths: 38 62

   * - Request
     - Answer
   * - ``GET /api/state``
     - Everything the UI shows (see below)
   * - ``GET /api/builds/{id}``
     - One build and its jobs, for its dialog
   * - ``GET /api/commands/{id}``
     - The full command of a job. The ID is ``command`` of the job in its build
   * - ``GET /api/helpers/{name}/history``,
       ``GET /api/initiators/{name}/history``
     - The last hour of a machine, for its charts
   * - ``GET /api/stats``
     - Totals, per-initiator totals, utilization, top fallback reasons
   * - ``GET /api/builds.json``
     - All builds in the history with their jobs
   * - ``GET /api/audit``
     - The audit log, newest first
   * - ``GET /api/me``
     - ``{"user": ..., "role": ..., "login": true|false}``
   * - ``GET /api/update``, ``GET /api/update/latest``,
       ``GET /api/update/download/...``
     - Builds offered for automatic updates, and their downloads; see
       :ref:`update-api`
   * - ``POST /api/helpers/{name}``
     - Change a helper's settings
   * - ``POST /api/initiators/{name}``
     - Change an initiator's pool, priority or comment
   * - ``POST /api/settings``
     - Change the farm settings
   * - ``POST /api/pools/rename``
     - Rename a pool: ``{"name": "release", "to": "rel"}``
   * - ``POST /api/pools``, ``POST /api/pools/remove``
     - Add or remove the pool ``{"name": "release"}``. A pool in use can't be
       removed (``409``)
   * - ``POST /api/builds/clear``
     - Delete all builds and their jobs
   * - ``POST /api/fallback-reasons/clear``
     - Count the top fallback reasons again from now on
   * - ``POST /api/release-check``
     - Ask GitHub now for a :doc:`new release </updates>`. ``release`` in the answer has
       its ``version``, ``url`` and ``notes``, or is ``null``
   * - ``POST /api/join-code``
     - Create a :ref:`join code <join-codes>` for a machine. Without a
       login, only over ``127.0.0.1``
   * - ``POST /api/helpers/{name}/cancel``
     - stop a job on a helper, admin only: ``{"job": ID}``, with an ``id`` from
       ``running_jobs`` in ``GET /api/state``
   * - ``POST /api/helpers/{name}/upgrade``,
       ``POST /api/initiators/{name}/upgrade``
     - :ref:`Upgrade <upgrade-button>` a machine to the newest version
   * - ``POST /api/helpers/{name}/forget``,
       ``POST /api/initiators/{name}/forget``
     - Remove a helper or initiator and its settings from the farm
   * - ``POST /api/helpers/{name}/allow``,
       ``POST /api/initiators/{name}/allow``
     - Let a removed helper or initiator connect again
   * - ``GET /download/{file}``
     - A release archive for new machines, from ``downloads`` next to the state
       file or from the update directory. Needs no login
   * - ``GET /install.sh``, ``GET /install.ps1``
     - The :ref:`install script <add-machine>` for new machines, Linux and Windows.
       Needs no login
   * - ``GET /docs/``
     - The documentation, from ``docs`` next to the program; without it, a
       redirect to the public one. Needs no login
   * - ``POST /api/password``
     - Change your own password (``{"old": ..., "new": ...}``)
   * - ``POST /api/login``, ``POST /api/logout``
     - Sign in (``{"user": ..., "password": ...}``, sets the session
       cookie) and out

``GET /api/state``
~~~~~~~~~~~~~~~~~~

.. code-block:: console

   $ curl -s http://127.0.0.1:7680/api/state | jq '.totals'
   {
     "helpers_online": 5,
     "slots_offered": 76,
     "running": 12,
     "jobs": 4812,
     "cached": 1204,
     "remote": 3101,
     "demand": 30
   }

Top-level keys: ``version``, ``totals``, ``settings`` (the farm settings),
``helpers``, ``initiators``, ``pools``, ``removed``, ``builds`` (the latest 200, newest
first) and ``jobs`` (the latest 100, newest first). Each helper looks like
this:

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
     "settings": { "enabled": true, "slots": null, "pool": null,
                   "max_load": null, "min_free_mem_mb": null, "comment": null },
     "jobs_done": 1730,
     "pool": "default",
     "own_pool": "default",
     "machine": { "processor": "AMD Ryzen 9 5950X 16-Core Processor", "cores": "16",
                  "threads": "32", "max_mhz": "5083", "memory_mb": "64216",
                  "system": "Ubuntu 24.04.1 LTS", "kernel": "6.8.0-45-generic" },
     "unreachable": null
   }

``machine`` is what the helper told about its machine when it connected. All values
are texts. Values it doesn't know are missing, and an older version tells nothing.
Initiators have it too.
``unreachable`` says why the coordinator can't connect to the helper's port
(``null``: it can, or it isn't checked yet). ``own_slots`` is the helper's ``--slots``, ``slots`` what it currently
donates; ``own_pool`` is its ``--pool``, ``pool`` the effective one. Each
initiator has ``name``, ``online``, ``jobs``, ``pool``, ``own_pool``,
``priority``, ``own_priority``, ``local_slots``, ``demand`` (``remote`` and
``waiting``), ``max_remote`` (its current limit, ``null`` for none) and
``settings``. Builds have ``started`` and ``last`` in seconds since the Unix
epoch, ``started_ms``, ``ended_ms`` and ``wall_ms`` in milliseconds, the
outcome counts, ``failed``, ``job_millis``, ``saved_ms`` and
``served_bytes``.

``GET /api/builds/{id}``
~~~~~~~~~~~~~~~~~~~~~~~~

.. code-block:: console

   $ curl -s http://127.0.0.1:7680/api/builds/42 | jq '.jobs[0]'
   {
     "build": 42,
     "initiator": "alice@ws-alice",
     "label": "src/parser.c",
     "outcome": "remote",
     "detail": "build1 (exec)",
     "host": "build1",
     "lane": 3,
     "started_ms": 1767001234567,
     "millis": 1830,
     "served_bytes": 48211,
     "finished": 1767001236,
     "success": true,
     "initiator_slots": 8,
     "command": 1730
   }

``outcome`` is ``local``, ``remote``, ``cached`` or ``fallback``. ``host``
is the helper a job ran on (or tried, for fallbacks), empty for the
initiator; ``lane`` is the slot number on that machine (``null`` for cache
hits). Jobs that have dropped out of the history aren't listed. ``command`` is the ID
for ``GET /api/commands/{id}``. It is missing if the command is not known.

``GET /api/helpers/{name}/history``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The last hour, one point every 10 seconds, oldest first. The same exists for
``/api/initiators/{name}/history``. Points have ``t`` (seconds since the Unix
epoch) and ``running``. Helpers also have ``slots``, ``load`` and
``free_mem_mb``, initiators ``waiting``. There are no points while a machine is
offline. The coordinator keeps them only in memory.

``GET /api/stats``
~~~~~~~~~~~~~~~~~~

``totals`` and ``initiators`` (each: ``name``, ``builds``, ``jobs``,
``remote``, ``local``, ``cached``, ``fallback``, ``failed``, ``job_millis``,
``saved_ms``) over the builds in the history; ``utilization``: up to 360
points ``{"t", "busy", "offered", "demand"}`` (averaged when there are more
samples); ``fallback_reasons``: the ten most common ``{"reason", "count"}``.

``GET /api/builds.json``
~~~~~~~~~~~~~~~~~~~~~~~~

All builds in the history, oldest first: ``{"builds": [{"build": {...}, "jobs":
[...]}]}``. Each entry looks like the answer of ``GET /api/builds/{id}``, but its
jobs have no ``tag``.

.. code-block:: console

   $ curl -s -H "Authorization: Bearer $TOKEN" -o builds.json http://coord:7680/api/builds.json

``POST /api/helpers/{name}``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Changes one helper's settings. All keys are optional; keys you leave out
keep their value. ``null`` removes an
override, so the helper uses its own setting or the farm's again. The keys are
``enabled``, ``slots``, ``pool``, ``max_load``, ``min_free_mem_mb`` and
``comment``. ``pool`` can have several names: ``"release,default"``. Unknown
keys are refused. The answer is the helper's new settings.

.. code-block:: console

   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"enabled": false}' \
       http://127.0.0.1:7680/api/helpers/ws-bob
   {"enabled":false,"slots":null,"pool":null,"max_load":null,"min_free_mem_mb":null,"comment":null}
   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"enabled": true, "slots": 2, "pool": "release"}' \
       http://127.0.0.1:7680/api/helpers/ws-bob
   {"enabled":true,"slots":2,"pool":"release","max_load":null,"min_free_mem_mb":null,"comment":null}

The name is the helper's registered name (URL-encode special characters).
Helpers that are currently connected, or have stored settings, can be
changed.

``POST /api/initiators/{name}``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Changes one initiator's settings: ``enabled``, ``max_remote`` (its own limit
instead of the farm's), ``pool``, ``priority`` (1 to 1000) and ``comment``.
``null`` returns to the initiator's own setting or the farm's.

.. code-block:: console

   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"priority": 3}' \
       http://127.0.0.1:7680/api/initiators/alice%40ws-alice
   {"enabled":true,"max_remote":null,"pool":null,"priority":3,"comment":null}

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

.. _state-file:

State file
----------

Settings made in the UI or through the API are written to the
:option:`--state` file right away (atomically, through a temporary file next
to it). The directory is created if needed. Builds and jobs are kept in the
:ref:`history files <history>` next to it.

.. code-block:: json

   {
     "settings": {
       "max_remote_per_initiator": 32,
       "max_load": 0.5,
       "min_free_mem_mb": null
     },
     "helpers": {
       "ws-bob": { "enabled": false, "slots": null, "pool": null, "comment": null },
       "build3": { "enabled": true, "slots": 8, "pool": "release", "comment": "4th floor" }
     },
     "initiators": {
       "alice@ws-alice": { "pool": null, "priority": 3, "comment": null }
     }
   }

Helpers and initiators with default settings are not listed. You can edit
the file while the coordinator is stopped; it refuses to start if the file
isn't valid JSON.

.. _coordinator-security:

Security
--------

* :option:`--listen` without :option:`--tls` lets anyone who can reach the
  port register a helper (and so receive jobs from initiators) or read the
  list of helpers. Use TLS on any network you don't fully trust.
* Without :option:`--users`, the UI and API have no login and listen on
  loopback by default. With it, see :ref:`coordinator-login`; the UI is
  plain HTTP, so use an HTTPS reverse proxy on networks you don't trust.
* ``POST`` requests from browsers need the ``X-Corefarm: 1`` header:
  browsers can't send a custom header to another site without the server's
  permission, which this server never gives, so a malicious web page can't
  change your settings through your browser. Session cookies are
  ``SameSite=Strict`` as well.

See :doc:`../security`.
