A team farm with TLS
====================

This example sets up a farm for a team: three dedicated build servers as
helpers, plus every developer workstation donating a few cores outside office
hours or when idle. A coordinator keeps track of the helpers, so nobody
maintains helper lists, and shows all builds in a web UI. All traffic is
authenticated and encrypted.

.. code-block:: text

   build1                   corefarm-coordinator              (one per farm)
   build1, build2, build3   corefarm-helper --slots 32        (dedicated)
   ws-alice, ws-bob, ...    corefarm-helper --slots 4         (workstations)
                            corefarmd on every workstation

1. Set up the coordinator
-------------------------

Run the :ref:`setup script <setup-script>` on ``build1``. Make it a coordinator and
a helper, and set a password for the web UI:

.. code-block:: console

   $ ./setup.sh

It creates the certificates and starts the services. Make a backup of
``/opt/corefarm/ca/ca.key`` and keep it secret.

The web UI has no HTTPS. To let the whole team open it in a network you don't
trust, put it behind an HTTPS reverse proxy.

The team can get its own logins, for example to only look at the builds. See
:option:`--users <corefarm-coordinator --users>`.

2. Add all other machines
-------------------------

Open ``http://build1:7680/`` and click :ref:`Add a machine <add-machine>`. Run the
command on ``build2``, ``build3`` and every workstation. Each machine is then a helper
and an initiator.

Open these TCP ports in your firewall:

* 7690 and 7680 on ``build1``, from all machines (coordinator, web UI),
* 7700 on every helper, from all workstations (jobs).

All these initiators share one certificate. If you want to see who sent a job, or
lock out one person when they leave, give each one :ref:`their own certificate
<issue-certs>`.

3. Settings for each machine
----------------------------

Click a machine in the web UI:

* **Build servers**: switch off *initiator* if nobody builds there.
* **Workstations**: donate only a few slots, only in the evening and at night, and
  only while the machine is idle. For example 4 slots, schedule ``18:00-08:00`` and
  maximum load ``0.5``.

Outside the schedule, or while the machine's own load is above 0.5 per CPU, the
helper pauses and gets no jobs. No schedule means around the clock.

You can also write these settings into the ``[helper]`` section of the machine's
config file:

.. code-block:: toml

   [helper]
   slots = 4
   schedule = ["18:00-08:00"]
   max_load = 0.5

4. Share the farm
-----------------

When several developers build at the same time, the coordinator shares the farm
between them. The CI machine can get a bigger share: click it and set the priority
to 4. To keep one big build from taking the whole farm even when nobody else
builds, set *Max remote jobs per initiator* in the farm settings, for example to
64. See :ref:`fair-share`.

If the release team should have the three build servers to themselves, put them and
the release machines in their own pool, for example ``release``. Everybody else then
uses the donated cores of the workstations. See :ref:`pools`.

.. note::

   The coordinator offers every helper to every initiator, also the helper on the
   developer's own workstation. Jobs sent there compete with the local jobs. The
   maximum load makes that helper pause while its machine is busy.

5. Shared SDKs
--------------

If projects include headers from a shared SDK outside the repository, export
it on each workstation so those compiles stay remote:

.. code-block:: toml

   # ~/.config/corefarm/config.toml
   [daemon]
   exports = ["/opt/vendor-sdk", "/home/alice/sdks"]

(Everything under ``/opt`` is exported by default.)

6. Build
--------

.. code-block:: console

   $ /opt/corefarm/corefarm run -- make -j128

Because helpers cache files by content, the first build of the day on a helper
fetches the toolchain once; everyone with the same toolchain profits from it.

Developers who switch branches or run ``make clean`` often can also turn on
the :doc:`result cache <../cache>` (``[cache] enabled = true``).

Day-to-day
----------

In the web UI you can:

* switch a helper off (maintenance, a colleague needs their machine),
* change how many slots a helper donates, without touching the machine,
* see which builds ran, how much ran remotely, from the cache or fell back,
  and why; click a build for its timeline, with one lane per slot,
* follow farm utilization and the estimated time saved, and download the
  history as JSON for reports,
* check the audit log for who changed what.

``corefarm run`` also prints a summary when a build ends, so developers see
how much of their build ran on the farm without opening the UI:

.. code-block:: text

   [corefarm] build finished in 2 min 05 s: 1890 jobs (1620 remote, 240 local, 22 cached, 8 fallback), cache hits 1 %

Settings made there survive coordinator restarts. For scripts, the same
actions are available through the :ref:`JSON API <coordinator-api>`:

.. code-block:: console

   $ /opt/corefarm/corefarm-coordinator gen-token maintenance admin     # once; add the [[token]] entry
   $ curl -s -X POST -H "Authorization: Bearer $TOKEN" -d '{"enabled": false}' \
       http://127.0.0.1:7680/api/helpers/ws-bob

A standby coordinator
---------------------

To keep discovery working while ``build1`` is down, run a second coordinator
on ``build2`` and list both everywhere (``coordinator = ["build1:7690",
"build2:7690"]``). Helpers and daemons use ``build1`` while it answers and
move to ``build2`` when it doesn't. The two don't share settings or history;
see :ref:`coordinator-failover`.

Without a coordinator
---------------------

A coordinator is optional. Without one, every developer lists the helpers
themselves:

.. code-block:: toml

   # ~/.config/corefarm/config.toml
   [daemon]
   helpers = ["build1:7700=32", "build2:7700=32", "build3:7700=32", "ws-alice:7700=4", "ws-bob:7700=4"]
   tls = "/home/alice/.config/corefarm/tls"

List every helper except the developer's own machine. Helpers that are
switched off are skipped automatically and picked up again when they come
back. ``--schedule`` and ``--max-load`` work without a coordinator, too. You
can also combine both: static ``--helper`` entries are used in addition to
the helpers from the coordinator.

Checklist
---------

* ``sandbox: yes`` and ``tls: yes`` in every helper's startup line.
* ``registered with coordinator build1:7690`` in every helper's log, and every
  helper listed in the UI.
* No ``WARNING: no --tls`` lines in helper or coordinator logs.
* ``corefarmd`` logs ``connected to coordinator`` and one
  ``(from coordinator)`` line per helper.
* The first build shows ``remote ... exec`` lines; the second shows small
  ``served`` values.
