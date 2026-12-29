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

.. tip::

   With the :ref:`.deb or .rpm packages <packages>`, the binaries are in
   ``/usr/bin`` and the units are installed already: put the options below
   into ``/etc/corefarm/config.toml`` (see :doc:`../configuration/config-file`)
   instead of editing ``ExecStart``, then ``systemctl enable --now`` the
   service. The ``ExecStart`` lines below are for binaries installed by hand
   into ``/usr/local/bin``.

1. Create certificates
----------------------

On an admin machine:

.. code-block:: console

   $ corefarm certs init farm-tls
   $ ls farm-tls
   ca.key  ca.pem  helper.key  helper.pem  initiator.key  initiator.pem  issued

Store ``ca.key`` somewhere safe (a password manager or offline). Copy
``ca.pem``, ``helper.pem`` and ``helper.key`` to every helper and the
coordinator, into ``/etc/corefarm/tls``.

Give every developer a :ref:`join bundle <join-bundle>` with their own
certificate and a ready configuration:

.. code-block:: console

   $ corefarm certs bundle --ca farm-tls --name alice --coordinator build1:7690
   wrote alice.tar (certificate "alice", expires 2029-12-27)

Alice installs it with ``corefarm init --join alice.tar`` (or unpacks it by
hand into ``~/.config/corefarm``, see :ref:`join-bundle`). Helper logs and
the coordinator then show ``alice (initiator)`` for her jobs, and when she
leaves, ``corefarm certs revoke --ca farm-tls alice`` locks her certificate
out (copy ``farm-tls/revoked.txt`` to ``/etc/corefarm/tls`` on the helpers
and the coordinator). ``corefarm certs list farm-tls`` shows every
certificate and when it expires.

If your farm uses certificates from a version before M4, create a new set:
older helper certificates can't connect to a coordinator (see
:ref:`regenerate-certs`).

Or skip the copying: once the coordinator runs, helpers and developers can
get their certificates from it with a :ref:`join code <join-codes>`.

2. Coordinator
--------------

On ``build1``, install the coordinator unit from
:doc:`../configuration/services`:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-coordinator --listen 0.0.0.0:7690 \
       --tls /etc/corefarm/tls --state /var/lib/corefarm/coordinator.json \
       --users /etc/corefarm/users.toml

The users file gives the team leads admin rights and everybody else read
access to the build monitor:

.. code-block:: console

   $ read -rs pw && echo "$pw" | corefarm-coordinator hash-password
   pbkdf2-sha256$600000$1f0c...$9ab3...

.. code-block:: toml

   # /etc/corefarm/users.toml (readable by the coordinator's user only)
   [[user]]
   name = "lead"
   role = "admin"
   password = "pbkdf2-sha256$600000$1f0c...$9ab3..."

   [[user]]
   name = "team"
   role = "viewer"
   password = "pbkdf2-sha256$600000$a4e2...$07cd..."

The web UI listens on ``127.0.0.1:7680`` on ``build1``. Admins reach it
through an SSH tunnel:

.. code-block:: console

   $ ssh -L 7680:127.0.0.1:7680 build1
   $ xdg-open http://127.0.0.1:7680/

To let the whole team open it directly, put it behind an HTTPS reverse
proxy (the login protects it, HTTPS protects the password on the way).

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
later. When several developers build at the same time, the coordinator
shares the farm between them; the CI machine can get a bigger share with
``--priority 4`` (or in the UI: click the machine). To keep one developer's
big build from taking the whole farm even when nobody else builds, set
*Max remote jobs per initiator* in the UI's farm settings, for example to 64.
See :ref:`fair-share`.

If the release team should have the three build servers to themselves, put
them and the release machines in their own pool: ``--pool release`` on those
helpers and daemons (or set the pool in the UI). Everybody else then uses
the workstations' donated cores. See :ref:`pools`.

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
  and why; click a build for its timeline, with one lane per slot,
* follow farm utilization and the estimated time saved, and export the
  history as CSV for reports,
* check the audit log for who changed what.

``corefarm run`` also prints a summary when a build ends, so developers see
how much of their build ran on the farm without opening the UI:

.. code-block:: text

   [corefarm] build finished in 2 min 05 s: 1890 jobs (1620 remote, 240 local, 22 cached, 8 fallback), cache hits 1 %

Settings made there survive coordinator restarts. For scripts, the same
actions are available through the :ref:`JSON API <coordinator-api>`:

.. code-block:: console

   $ corefarm-coordinator gen-token maintenance admin     # once; add the [[token]] entry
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
