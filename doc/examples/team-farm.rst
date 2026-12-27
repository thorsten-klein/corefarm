A team farm with TLS
====================

This example sets up a farm for a team: three dedicated build servers as
helpers, plus every developer workstation donating a few cores when idle. All
traffic is authenticated and encrypted.

.. code-block:: text

   build1, build2, build3   corefarm-helper --slots 32       (dedicated)
   ws-alice, ws-bob, ...    corefarm-helper --slots 4        (workstations)
                            corefarmd on every workstation

1. Create certificates
----------------------

On an admin machine:

.. code-block:: console

   $ corefarmd gen-certs farm-tls
   $ ls farm-tls
   ca.key  ca.pem  helper.key  helper.pem  initiator.key  initiator.pem

Store ``ca.key`` somewhere safe (a password manager or offline). Distribute:

* to every helper: ``ca.pem``, ``helper.pem``, ``helper.key`` into
  ``/etc/corefarm/tls``,
* to every developer: ``ca.pem``, ``initiator.pem``, ``initiator.key`` into
  ``~/.config/corefarm/tls``.

2. Helpers
----------

On the build servers, install the systemd unit from
:doc:`../configuration/services` with:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-helper --listen 0.0.0.0:7700 --slots 32 \
       --workdir /var/lib/corefarm --cache-size 51200 --tls /etc/corefarm/tls

On workstations, donate a few cores at low priority:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-helper --listen 0.0.0.0:7700 --slots 4 \
       --workdir /var/lib/corefarm --tls /etc/corefarm/tls
   Nice=19
   CPUWeight=10

``CPUWeight`` and ``Nice`` make local work win whenever the workstation is
busy.

Open TCP port 7700 between workstations and helpers in your firewall.

3. Daemons
----------

Every developer runs ``corefarmd`` as a user service (see
:doc:`../configuration/services`):

.. code-block:: text

   ExecStart=/usr/local/bin/corefarmd --tls %h/.config/corefarm/tls \
       --helper build1:7700=32 --helper build2:7700=32 --helper build3:7700=32 \
       --helper ws-alice:7700=4 --helper ws-bob:7700=4

List every helper except the developer's own machine. Helpers that are
switched off are skipped automatically and picked up again when they come
back.

4. Shared SDKs
--------------

If projects include headers from a shared SDK outside the repository, export
it on each workstation so those compiles stay remote:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarmd ... --export /opt/vendor-sdk --export /home/alice/sdks

(Everything under ``/opt`` is exported by default.)

5. Build
--------

.. code-block:: console

   $ corefarm run -- make -j128

Because helpers cache files by content, the first build of the day on a helper
fetches the toolchain once; everyone with the same toolchain profits from it.

Checklist
---------

* ``sandbox: yes`` and ``tls: yes`` in every helper's startup line.
* No ``WARNING: no --tls`` lines in helper logs.
* ``corefarmd`` lists every helper as reachable at startup.
* The first build shows ``remote ... exec`` lines; the second shows small
  ``served`` values.
