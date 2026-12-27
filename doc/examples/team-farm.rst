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

1. Create certificates
----------------------

On an admin machine:

.. code-block:: console

   $ corefarmd gen-certs farm-tls
   $ ls farm-tls
   ca.key  ca.pem  helper.key  helper.pem  initiator.key  initiator.pem

Store ``ca.key`` somewhere safe (a password manager or offline). Distribute:

* to every helper and the coordinator: ``ca.pem``, ``helper.pem``,
  ``helper.key`` into ``/etc/corefarm/tls``,
* to every developer: ``ca.pem``, ``initiator.pem``, ``initiator.key`` into
  ``~/.config/corefarm/tls``.

If your farm uses certificates from a version before M4, create a new set:
older helper certificates can't connect to a coordinator (see
:ref:`regenerate-certs`).

2. Coordinator
--------------

On ``build1``, install the coordinator unit from
:doc:`../configuration/services`:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-coordinator --listen 0.0.0.0:7690 \
       --tls /etc/corefarm/tls --state /var/lib/corefarm/coordinator.json

The web UI listens on ``127.0.0.1:7680`` on ``build1``. Admins reach it
through an SSH tunnel:

.. code-block:: console

   $ ssh -L 7680:127.0.0.1:7680 build1
   $ xdg-open http://127.0.0.1:7680/

3. Helpers
----------

On the build servers, install the helper unit from
:doc:`../configuration/services` with:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-helper --listen 0.0.0.0:7700 --slots 32 \
       --workdir /var/lib/corefarm --cache-size 51200 --tls /etc/corefarm/tls \
       --coordinator build1:7690

On workstations, donate a few cores at low priority, only in the evening and
at night, and only while the machine is otherwise idle:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-helper --listen 0.0.0.0:7700 --slots 4 \
       --workdir /var/lib/corefarm --tls /etc/corefarm/tls \
       --coordinator build1:7690 --schedule 18:00-08:00 --max-load 0.5
   Nice=19
   CPUWeight=10

``CPUWeight`` and ``Nice`` make local work win whenever the workstation is
busy. Outside the schedule, or while its own load is above 0.5 per CPU, the
helper pauses and the coordinator stops offering it. Leave out
``--schedule`` to donate around the clock.

The same settings fit into ``/etc/corefarm/config.toml`` instead (see
:doc:`../configuration/config-file`):

.. code-block:: toml

   [helper]
   listen = "0.0.0.0:7700"
   slots = 4
   workdir = "/var/lib/corefarm"
   tls = "/etc/corefarm/tls"
   coordinator = "build1:7690"
   schedule = ["18:00-08:00"]
   max_load = 0.5

Helpers register under their host name. Check the UI: every helper should
show up as ``available`` (or ``paused: outside the schedule``).

Open these TCP ports in your firewall:

* 7690 on ``build1``, from all helpers and workstations (coordinator),
* 7700 on every helper, from all workstations (jobs).

4. Daemons
----------

Every developer runs ``corefarmd`` as a user service (see
:doc:`../configuration/services`):

.. code-block:: text

   ExecStart=/usr/local/bin/corefarmd --tls %h/.config/corefarm/tls \
       --coordinator build1:7690

Or with no options at all, and the settings in
``~/.config/corefarm/config.toml``:

.. code-block:: toml

   [daemon]
   coordinator = "build1:7690"
   tls = "/home/alice/.config/corefarm/tls"

The daemon learns every helper from the coordinator, including helpers added
later. To keep one developer's big build from taking the whole farm, set
*Max remote jobs per initiator* in the UI's farm settings, for example to 64.

.. note::

   The coordinator offers every helper to every daemon, including the
   helper on the developer's own workstation. Jobs sent there compete with
   the local jobs; ``--max-load`` makes that helper pause while its machine
   is busy.

5. Shared SDKs
--------------

If projects include headers from a shared SDK outside the repository, export
it on each workstation so those compiles stay remote:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarmd ... --export /opt/vendor-sdk --export /home/alice/sdks

(Everything under ``/opt`` is exported by default.)

6. Build
--------

.. code-block:: console

   $ corefarm run -- make -j128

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
  and why.

Settings made there survive coordinator restarts. For scripts, the same
actions are available through the :ref:`JSON API <coordinator-api>`:

.. code-block:: console

   $ curl -s -X POST -H 'X-Corefarm: 1' -d '{"enabled": false}' \
       http://127.0.0.1:7680/api/helpers/ws-bob

Without a coordinator
---------------------

A coordinator is optional. Without one, every developer lists the helpers
themselves:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarmd --tls %h/.config/corefarm/tls \
       --helper build1:7700=32 --helper build2:7700=32 --helper build3:7700=32 \
       --helper ws-alice:7700=4 --helper ws-bob:7700=4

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
