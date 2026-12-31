Automatic updates
=================

Helpers and initiator daemons can update themselves from the
:doc:`coordinator <configuration/corefarm-coordinator>`. You put a release on
the coordinator once; every helper downloads it, waits until it has no jobs
running and restarts with the new version. Nothing needs internet access but
the machine you download the release on: the coordinator hosts the files.

To upgrade one machine by hand, use the :ref:`button in the web UI
<upgrade-button>`, or :ref:`corefarm upgrade <upgrade>` on the machine.

.. _web-upgrade:

Upgrade in the web UI
---------------------

Open *Settings*, *Upgrade* in the coordinator's web UI. Paste a link to
``corefarm-<version>-all-systems.tar.gz``, or choose the file. Builds of GitHub
Actions need a login, so download them first and choose the file.

* The coordinator restarts with this version, newer or older. Its running
  jobs are not affected: they don't go through the coordinator.
* Helpers with a lower version install it on their own, when they have no jobs.
* *Add a machine* offers this version to new machines.

The coordinator asks GitHub every hour for a new release. If there is one, the web
UI shows a note below the top bar. *Upgrade* in the note downloads the release and
installs it, in one click. The request to GitHub has no data about your farm. Without
internet access, there is no note.

To check at once, click *Check for new release* in *Settings*, *Upgrade*. It fills in the
link of a new release. A new release can take some minutes until its package is ready.

To turn the hourly check off, set this and restart the coordinator. The button still
works:

.. code-block:: toml

   [coordinator]
   release_check = false

The web UI has no root rights. So the program in the installation directory stays
as it is. The new one is in ``upgrade`` next to the state file, and the installed
one starts it. If it doesn't start, the next start uses the installed version
again. ``corefarm upgrade`` with another version also ends this.

You need the ``admin`` role. Without a login, it only works over ``127.0.0.1``.
An admin can this way run any program on the coordinator and on all helpers that
update themselves, as the user of the service. To forbid it, set this and restart
the coordinator:

.. code-block:: toml

   [coordinator]
   web_upgrade = false

A coordinator on Windows can't restart this way. It still gives the package to
helpers. Upgrade the coordinator itself with ``corefarm upgrade FILE``.

.. _upgrade-button:

Upgrade one machine
-------------------

Click a machine in the web UI. Its dialog shows the version of its helper and of
its initiator, each with a button to upgrade. The button is grey if there is no
upgrade. Move the mouse over it to see why: for example, the machine is offline, or
the coordinator has no newer version for it. You need the ``admin`` role.

* The upgrade starts when no job is running.
* It works for initiators without ``auto_update``, too. To forbid it on a machine,
  set ``auto_update = false``. An admin of the web UI can otherwise run any
  program on it, as its user.
* It replaces ``corefarmd`` or ``corefarm-helper``, not the ``corefarm`` program.
  :ref:`corefarm upgrade <upgrade>` replaces all programs.
* It does not work for programs older than this button, and not for a helper on
  Windows that can't write to its own directory. Use ``corefarm upgrade`` there.

How it works
------------

1. ``corefarm-helper`` (and ``corefarmd``, if enabled) asks the coordinator
   for a newer build of itself when it connects and then every 10 minutes. It sends
   its program name, version and target triple (for example
   ``x86_64-unknown-linux-musl``).
2. The coordinator answers with the newest version it has for that program
   and target, or the :ref:`pinned <pinning-updates>` one, with its size and
   SHA-256 checksum. A Linux agent built for glibc also takes the static
   ``musl`` build of its architecture.
3. If that version is newer than the running one (or pinned and different),
   the agent downloads the program file over the same connection it uses to
   register, so :option:`corefarm-coordinator --tls` protects it too, and
   checks the size and the checksum. A file that doesn't match is deleted.
4. The helper stops taking new jobs (initiators see it as paused,
   ``updating to VERSION``) and waits until its running jobs have finished.
   An update doesn't interrupt a job, unless it hangs: a helper waits at most
   one minute longer than its :option:`corefarm-helper --timeout`.
   ``corefarmd`` can't refuse jobs, so it waits until no job holds or waits
   for a slot.
5. It replaces its executable and restarts with the same arguments:

   * **Linux, macOS:** the new file is written next to the executable and
     renamed over it, then the process ``exec``\ s it: same process ID, so
     systemd doesn't notice.
   * **Windows:** the running ``.exe`` is renamed to ``.exe.old`` and the new
     file takes its place; the ``.old`` file is removed at the next start. A
     helper started from a console starts the new version and exits. Under
     the service manager it exits with code 75, and the service's restart
     setting (made by ``service install``) starts the new version 10 seconds
     later.

   If the executable's directory isn't writable by the agent's user (for
   example ``/opt/corefarm``), the new version is kept in a
   staging directory instead and started from there: ``update`` in the
   helper's :option:`--workdir <corefarm-helper --workdir>`, or
   ``~/.local/state/corefarm/update`` for ``corefarmd``. After a restart by
   the service manager the installed version runs again, finds the staged
   file and switches to it without downloading it again. A Windows service
   must be able to write its own directory to update.

After the restart the agent registers again, and the coordinator's web UI
shows its new version.

Helpers update automatically unless you turn it off; ``corefarmd`` only when
you turn it on or click the :ref:`button <upgrade-button>`, as it runs on developer
machines:

.. code-block:: toml

   [helper]
   auto_update = false     # default: true

   [daemon]
   auto_update = true      # default: only with the button

With ``auto_update = false``, the button does not work either. The agent still reports its version and logs
when a newer one is available.

.. _publishing-updates:

Publishing a release
--------------------

The coordinator keeps the builds it offers in its update directory:
:option:`--update-dir <corefarm-coordinator --update-dir>` or
``[coordinator] update_dir``, by default ``updates`` next to the state file
(``/var/lib/corefarm/updates`` with the systemd unit). Inside, there
is one file per version, target and program:

.. code-block:: text

   updates/
     0.3.0/
       x86_64-unknown-linux-musl/   corefarm  corefarmd  corefarm-helper  corefarm-coordinator
       aarch64-unknown-linux-musl/  ...
       x86_64-pc-windows-msvc/      corefarm.exe  corefarmd.exe  corefarm-helper.exe  ...

The easiest way is the upgrade in the web UI. To fill the directory by hand, unpack
the package of the release and copy its archives into the directory:

.. code-block:: console

   $ tar xf corefarm-v0.3.0-all-systems.tar.gz
   $ cp corefarm-v0.3.0-all-systems/packages/* /var/lib/corefarm/updates/

Within 10 seconds the coordinator unpacks the programs into
``0.3.0/<target>/``. If you put a ``SHA256SUMS`` file next to the archives, it checks
them first. An archive that fails the check is not offered, and the
coordinator logs why. Archive names are
``corefarm-<version>-<target>.tar.gz`` (or ``.zip``); a leading ``v`` in the
version is fine.

Or use ``update add``, which does the same and also takes single programs,
for example a build of your own:

.. code-block:: console

   $ corefarm-coordinator update add corefarm-v0.3.0-x86_64-unknown-linux-musl.tar.gz
   $ corefarm-coordinator update add target/release/corefarm-helper --version 0.3.1-rc.1
   $ corefarm-coordinator update add corefarm-helper.exe --version 0.3.1-rc.1 --target x86_64-pc-windows-msvc
   $ corefarm-coordinator update list

``--version`` and ``--target`` default to what the archive name says; a
single program needs ``--version``, and its target defaults to the
coordinator machine's. Pass the same ``--update-dir``, ``--state`` or
``--config`` as the running coordinator, or run it as the same user with the
same configuration file, so both use the same directory. To withdraw a
version, delete its directory.

Versions are compared as `semantic versions <https://semver.org>`_:
``0.10.0`` is newer than ``0.9.0``, and ``1.0.0-rc.1`` is older than
``1.0.0``.

.. _pinning-updates:

Pinning and rolling back
------------------------

Set ``update_pin`` on the coordinator to offer one version to the whole farm
instead of the newest. Agents then install it even when it is older than
what they run, so this is also how you roll back:

.. code-block:: toml

   [coordinator]
   update_pin = "0.2.1"

Restart the coordinator after changing it. A single helper or initiator can
pin itself with ``update_version`` in its own section, which wins over the
coordinator's choice:

.. code-block:: toml

   [helper]
   update_version = "0.2.1"

A pinned version that the coordinator doesn't have is ignored: the agent
keeps running what it has.

.. _update-api:

Web API
-------

The web UI shows its own version in the footer. Each machine shows its version, with a
marker while an update is pending. A pinned version is in the top bar. The same is in ``GET /api/state`` (``update``, and ``version``,
``target``, ``update`` and ``upgrading`` for each helper and initiator).

The update directory is also served through the JSON API, so you can install
new machines from the coordinator instead of the internet. Like the rest of
the API, it needs a login or an API token when :option:`corefarm-coordinator
--users` is set (the viewer role is enough).

``GET /api/update``
   Everything offered: ``{"enabled", "pin", "dir", "offered": [...],
   "artifacts": [{"program", "version", "target", "file", "sha256", "size",
   "url"}, ...]}``.

``GET /api/update/latest?target=TRIPLE&program=PROGRAM``
   The build an agent of that target would be offered: ``{"program",
   "version", "target", "file", "sha256", "size", "url", "pinned"}``, or
   ``404``. ``program`` defaults to ``corefarm-helper``, ``target`` to the
   coordinator's own.

``GET /api/update/download/VERSION/TARGET/FILE``
   The program file itself.

.. code-block:: console

   $ curl -s 'http://127.0.0.1:7680/api/update/latest?target=x86_64-unknown-linux-musl' | jq .
   {
     "program": "corefarm-helper",
     "version": "0.3.0",
     "target": "x86_64-unknown-linux-musl",
     "file": "corefarm-helper",
     "sha256": "5c1f...",
     "size": 9437184,
     "url": "/api/update/download/0.3.0/x86_64-unknown-linux-musl/corefarm-helper",
     "pinned": false
   }
   $ curl -so corefarm-helper http://127.0.0.1:7680/api/update/download/0.3.0/x86_64-unknown-linux-musl/corefarm-helper
   $ echo "5c1f...  corefarm-helper" | sha256sum -c

Compatibility
-------------

The update check uses its own requests, which the coordinator answers
whatever protocol version the agent speaks. A helper too old to register with
a newer coordinator can therefore still update itself. Update the coordinator
first, then publish the release on it.
