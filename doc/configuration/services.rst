Running as services
===================

For daily use, run helpers and the coordinator as system services and
``corefarmd`` as a user service, so they start with the machine and the login
session.

Instead of long ``ExecStart=`` lines, you can put the settings into
``/etc/corefarm/config.toml`` (see :doc:`config-file`).

Helper (systemd system service)
-------------------------------

Create a dedicated user and a directory for its certificates:

.. code-block:: console

   $ sudo useradd --system --create-home --home-dir /var/lib/corefarm corefarm
   $ sudo install -d -o corefarm -m 0700 /etc/corefarm/tls
   $ sudo install -o corefarm -m 0600 ca.pem helper.pem helper.key /etc/corefarm/tls/

``/etc/systemd/system/corefarm-helper.service``:

.. code-block:: ini

   [Unit]
   Description=corefarm helper
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=corefarm
   ExecStart=/usr/local/bin/corefarm-helper \
       --listen 0.0.0.0:7700 \
       --slots 16 \
       --workdir /var/lib/corefarm \
       --cache-size 20480 \
       --tls /etc/corefarm/tls
   Restart=on-failure
   # Lower priority than interactive work on this machine.
   Nice=10
   IOSchedulingClass=idle

   [Install]
   WantedBy=multi-user.target

.. code-block:: console

   $ sudo systemctl daemon-reload
   $ sudo systemctl enable --now corefarm-helper
   $ journalctl -u corefarm-helper -f

.. note::

   Don't add systemd sandboxing options such as ``PrivateUsers=``,
   ``ProtectSystem=`` or ``RestrictNamespaces=`` to this unit: they prevent
   the helper from creating its own, stricter per-job sandbox. Check the
   startup line for ``sandbox: yes``.

Coordinator (systemd system service)
------------------------------------

Run one coordinator per farm, for example on one of the build servers. It
needs the helper certificate (the same files as a helper) and a place for its
state file.

``/etc/systemd/system/corefarm-coordinator.service``:

.. code-block:: ini

   [Unit]
   Description=corefarm coordinator
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=corefarm
   ExecStart=/usr/local/bin/corefarm-coordinator \
       --listen 0.0.0.0:7690 \
       --ui 127.0.0.1:7680 \
       --tls /etc/corefarm/tls \
       --state /var/lib/corefarm/coordinator.json
   Restart=on-failure

   [Install]
   WantedBy=multi-user.target

.. code-block:: console

   $ sudo systemctl daemon-reload
   $ sudo systemctl enable --now corefarm-coordinator
   $ journalctl -u corefarm-coordinator -f

Unlike the helper, the coordinator doesn't sandbox anything, so systemd
hardening options such as ``ProtectSystem=strict`` (with
``ReadWritePaths=/var/lib/corefarm``) are fine here.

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

``~/.config/systemd/user/corefarmd.service``:

.. code-block:: ini

   [Unit]
   Description=corefarm initiator daemon

   [Service]
   ExecStart=/usr/local/bin/corefarmd \
       --helper buildbox1:7700=16 \
       --helper buildbox2:7700=16 \
       --tls %h/.config/corefarm/tls
   Restart=on-failure

   [Install]
   WantedBy=default.target

.. code-block:: console

   $ systemctl --user daemon-reload
   $ systemctl --user enable --now corefarmd
   $ journalctl --user -u corefarmd -f

With a coordinator, replace the ``--helper`` lines with
``--coordinator buildbox1:7690``.

The default socket, ``$XDG_RUNTIME_DIR/corefarm.sock``, is the same for the
service and your shells, so ``corefarm`` finds the daemon without further
setup.

macOS (launchd)
---------------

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

Start ``corefarmd`` at logon, for example with Task Scheduler:

.. code-block:: doscon

   > schtasks /Create /SC ONLOGON /TN corefarmd /TR "C:\tools\corefarm\corefarmd.exe --helper buildbox1:7700=16"
