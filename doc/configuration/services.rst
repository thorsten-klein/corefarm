Running as services
===================

For daily use, run helpers and the coordinator as system services and
``corefarmd`` as a user service, so they start with the machine and the login
session.

The :ref:`packages and the install script <prebuilt-binaries>` ship
ready-made units for all three. They live in the source tree under
``packaging/linux/systemd/``; this page shows them and how to set them up by
hand. Settings go into ``/etc/corefarm/config.toml`` (see
:doc:`config-file`) rather than into the units, so package upgrades don't
overwrite them.

Helper (systemd system service)
-------------------------------

``/usr/lib/systemd/system/corefarm-helper.service`` (packages) or
``/etc/systemd/system/corefarm-helper.service`` (``install.sh --helper``):

.. literalinclude:: ../../packaging/linux/systemd/corefarm-helper.service
   :language: ini

The packages and ``install.sh --helper`` create the ``corefarm`` user. To set
it up by hand, create the user, copy the unit from the source tree, and put
the certificates in place:

.. code-block:: console

   $ sudo useradd --system --user-group --home-dir /var/lib/corefarm --shell /usr/sbin/nologin corefarm
   $ sudo install -d -o corefarm -g corefarm -m 0750 /var/lib/corefarm
   $ sudo install -m 0644 packaging/linux/systemd/corefarm-helper.service /etc/systemd/system/
   $ sudo install -d -o corefarm -m 0700 /etc/corefarm/tls
   $ sudo install -o corefarm -m 0600 ca.pem helper.pem helper.key /etc/corefarm/tls/

Then configure and start it:

.. code-block:: toml

   # /etc/corefarm/config.toml
   [helper]
   listen = "0.0.0.0:7700"
   slots = 16
   cache_size_mb = 20480
   tls = "/etc/corefarm/tls"

.. code-block:: console

   $ sudo systemctl daemon-reload
   $ sudo systemctl enable --now corefarm-helper
   $ journalctl -u corefarm-helper -f
   $ sudo corefarm-helper status

The unit passes ``--workdir`` and ``--control`` itself, so
``corefarm-helper status``, ``pause`` and ``resume`` find the service's
control socket in ``/run/corefarm-helper`` (see
:ref:`helper-local-control`). The socket belongs to the ``corefarm`` user,
hence ``sudo``. To change options that the unit sets, use
``sudo systemctl edit corefarm-helper``.

.. note::

   Don't add systemd sandboxing options such as ``PrivateUsers=``,
   ``ProtectSystem=`` or ``RestrictNamespaces=`` to this unit: they prevent
   the helper from creating its own, stricter per-job sandbox. Check the
   startup line for ``sandbox: yes``.

Coordinator (systemd system service)
------------------------------------

Run one coordinator per farm, for example on one of the build servers. It
needs the helper certificate (the same files as a helper) and keeps its state
in ``/var/lib/corefarm/coordinator.json``.

.. literalinclude:: ../../packaging/linux/systemd/corefarm-coordinator.service
   :language: ini

.. code-block:: toml

   # /etc/corefarm/config.toml
   [coordinator]
   listen = "0.0.0.0:7690"
   ui = "127.0.0.1:7680"
   tls = "/etc/corefarm/tls"

.. code-block:: console

   $ sudo systemctl daemon-reload
   $ sudo systemctl enable --now corefarm-coordinator
   $ journalctl -u corefarm-coordinator -f

Unlike the helper, the coordinator doesn't sandbox anything, so the unit uses
systemd hardening (``ProtectSystem=strict`` with
``ReadWritePaths=/var/lib/corefarm``).

To reach the web UI from your machine, tunnel it:

.. code-block:: console

   $ ssh -L 7680:127.0.0.1:7680 buildbox1

and open ``http://127.0.0.1:7680/``.

Shared cache server (systemd system service)
--------------------------------------------

One :ref:`shared cache server <shared-cache>` per team is enough. It needs
disk space, little CPU, and the token files:

.. code-block:: console

   $ sudo install -d -o corefarm -m 0700 /var/lib/corefarm/cache
   $ openssl rand -hex 32 | sudo tee /etc/corefarm/cache-read.tokens
   $ openssl rand -hex 32 | sudo tee /etc/corefarm/cache-write.tokens
   $ sudo chown corefarm /etc/corefarm/cache-*.tokens
   $ sudo chmod 0400 /etc/corefarm/cache-*.tokens

``/etc/systemd/system/corefarm-cache.service``:

.. code-block:: ini

   [Unit]
   Description=corefarm shared result cache
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=corefarm
   ExecStart=/usr/local/bin/corefarm cache serve \
       --listen 0.0.0.0:7710 \
       --dir /var/lib/corefarm/cache \
       --max-size 102400 \
       --tls /etc/corefarm/tls \
       --read-token-file /etc/corefarm/cache-read.tokens \
       --write-token-file /etc/corefarm/cache-write.tokens
   Restart=on-failure
   ProtectSystem=strict
   ReadWritePaths=/var/lib/corefarm/cache
   NoNewPrivileges=yes

   [Install]
   WantedBy=multi-user.target

.. code-block:: console

   $ sudo systemctl daemon-reload
   $ sudo systemctl enable --now corefarm-cache
   $ journalctl -u corefarm-cache -f

Hand the read token to developers and the write token to CI (as a secret).
To rotate a token, add the new one as a second line, restart the service,
update the clients, then remove the old line and restart again.

Daemon (systemd user service)
-----------------------------

The packages install this unit to ``/usr/lib/systemd/user/``;
``install.sh --daemon`` puts it into ``~/.config/systemd/user/``:

.. literalinclude:: ../../packaging/linux/systemd/corefarmd.service
   :language: ini

``corefarmd`` reads its helpers or coordinator from your config file:

.. code-block:: toml

   # ~/.config/corefarm/config.toml
   [daemon]
   helpers = ["buildbox1:7700=16", "buildbox2:7700=16"]
   tls = "/home/me/.config/corefarm/tls"

.. code-block:: console

   $ systemctl --user daemon-reload
   $ systemctl --user enable --now corefarmd
   $ journalctl --user -u corefarmd -f

With a coordinator, replace ``helpers`` with
``coordinator = "buildbox1:7690"``.

The default socket, ``$XDG_RUNTIME_DIR/corefarm.sock``, is the same for the
service and your shells, so ``corefarm`` finds the daemon without further
setup.

macOS (launchd)
---------------

For helpers and the coordinator, use the :ref:`setup script <setup-script>`.
For ``corefarmd``, create
``~/Library/LaunchAgents/dev.corefarm.corefarmd.plist``:

.. code-block:: xml

   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0">
   <dict>
     <key>Label</key><string>dev.corefarm.corefarmd</string>
     <key>ProgramArguments</key>
     <array>
       <string>/usr/local/bin/corefarmd</string>
       <string>--socket</string><string>/tmp/corefarm-501.sock</string>
       <string>--helper</string><string>buildbox1:7700=16</string>
     </array>
     <key>RunAtLoad</key><true/>
     <key>KeepAlive</key><true/>
     <key>StandardErrorPath</key><string>/tmp/corefarmd.log</string>
   </dict>
   </plist>

Replace ``501`` with your user id (``id -u``), and set
``COREFARM_SOCKET=/tmp/corefarm-501.sock`` in your shell profile if your
shell defines ``XDG_RUNTIME_DIR``.

.. code-block:: console

   $ launchctl load ~/Library/LaunchAgents/dev.corefarm.corefarmd.plist

Windows
-------

Helpers and the coordinator run as Windows services. ``install-service.ps1``
from the release archive sets them up (see :ref:`windows-service-install`);
by hand, from an elevated prompt:

.. code-block:: doscon

   > corefarm-helper service install -- --config C:\ProgramData\corefarm\config.toml
   > corefarm-helper service start
   > corefarm-coordinator service install -- --config C:\ProgramData\corefarm\config.toml
   > corefarm-coordinator service start

See :ref:`helper-windows-service` for the options. The services run as
``NT AUTHORITY\LocalService``, which must be able to write the helper's
work directory and the coordinator's state file: set ``workdir`` and
``state`` in the config file to a directory it can write, such as
``C:\ProgramData\corefarm`` with the permissions ``install-service.ps1``
sets.

Start ``corefarmd`` at logon, for example with Task Scheduler:

.. code-block:: doscon

   > schtasks /Create /SC ONLOGON /TN corefarmd /TR "C:\Program Files\corefarm\corefarmd.exe"
