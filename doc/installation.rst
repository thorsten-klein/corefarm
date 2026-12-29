.. meta::
   :description: Install corefarm on Linux and Windows: build machines, helpers and
      the coordinator.

Installation
============

corefarm consists of four binaries. They are small, self-contained, and have
no runtime dependencies.

.. list-table::
   :header-rows: 1
   :widths: 28 72

   * - Binary
     - Needed on
   * - ``corefarm``, ``corefarmd``
     - every machine where you start builds (initiators)
   * - ``corefarm-helper``
     - every machine that donates cores
   * - ``corefarm-coordinator``
     - one machine per farm, if you use a :doc:`coordinator
       <configuration/corefarm-coordinator>`

Installing all of them everywhere is simplest.

**The easiest way:** run the :ref:`setup script <setup-script>` on the coordinator's
machine. For all other machines, copy the command from its web UI (*Add a
machine*). :doc:`getting-started` shows the steps.

.. _program-path:

Where the programs are
----------------------

.. list-table::
   :header-rows: 1

   * - Installed with
     - Programs
   * - setup script or *Add a machine*, Linux
     - ``/opt/corefarm/corefarm``
   * - setup script or *Add a machine*, Windows
     - ``C:\Program Files\corefarm\corefarm.exe``, also on the ``PATH``

The setup on Linux does not change your ``PATH``. So the commands in this
documentation use the full path ``/opt/corefarm/corefarm``. If your programs are
somewhere else, use that path. In the text, the program is just called
``corefarm``.

.. _download:

Download
--------

Releases are on the `releases page
<https://github.com/thorsten-klein/corefarm/releases>`_.

.. note::

   There is **no release yet**. Until then, take the newest build of the
   ``develop`` branch: open the `Build workflow
   <https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml?query=branch%3Adevelop>`_,
   click the newest green run and download
   ``corefarm-<version>-all-systems.tar.gz`` under *Artifacts*. This needs a GitHub
   login.

.. _prebuilt-binaries:

Prebuilt binaries
-----------------

Every release contains:

.. list-table::
   :header-rows: 1

   * - Platform
     - Files
   * - Linux x86_64 (static)
     - ``corefarm-<version>-x86_64-unknown-linux-musl.tar.gz``
   * - Linux aarch64 (static)
     - ``corefarm-<version>-aarch64-unknown-linux-musl.tar.gz``
   * - Windows x86_64
     - ``corefarm-<version>-x86_64-pc-windows-msvc.zip``
   * - all
     - ``SHA256SUMS`` (checksums of all files),
       ``corefarm-<version>-docs.pdf`` (this documentation as PDF),
       ``corefarm-<version>-all-systems.tar.gz`` (the archives for all systems, for the
       :ref:`setup script <setup-script>`)

Each archive contains all four binaries. The Linux binaries are
static, so the same files work on every distribution, with glibc (tested from
2.27) or musl. There are no macOS builds for now; on macOS, build
:ref:`from source <from-source>`.

Builds of the ``develop`` branch are attached to each run of the *Build* workflow on GitHub Actions. Their version has the number
of the run and the commit, for example ``0.1.0-dev.57.gabc1234``. The web UI and
``--version`` show it too.

.. _setup-script:

Setup script (Linux, Windows)
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

The setup script sets up the **coordinator**. All other machines are added in its
web UI.

:ref:`Download <download>` ``corefarm-<version>-all-systems.tar.gz``. It has the
packages for all systems and this documentation. Unpack it anywhere (Windows:
``tar xf corefarm-<version>-all-systems.tar.gz``) and run the setup script in it:

.. code-block:: console

   $ ./setup.sh          # Linux

.. code-block:: doscon

   > setup.cmd

It asks for what it needs, creates the certificates, starts the services and
checks that they work.

.. list-table::
   :header-rows: 1

   * - System
     - Directory
     - Services
   * - Linux
     - ``/opt/corefarm``
     - systemd
   * - Windows
     - ``C:\Program Files\corefarm`` (programs, CA),
       ``C:\ProgramData\corefarm`` (settings, state, logs)
     - Windows services

It asks for a **web UI password**. The user is ``admin``. You can change the
password in the web UI.

* With a password, the whole network can open the web UI at
  ``http://HOST:7680/``.
* Without one, only the coordinator's own machine can open it. Then you can't add
  other machines.

No password yet, or forgot it? Put a new one in a file and run
``sudo ./setup.sh --yes --password-file FILE``.

On Linux, it also sets up the **initiator** for the user who runs it: the builds
of this user go to the farm. Another user: ``--initiator USER``. None:
``--no-initiator``.

.. _add-machine:

Add a machine
^^^^^^^^^^^^^

Click *Add a machine* in the coordinator's web UI. It shows one command for each
system, ready to copy. Run it on the new machine. It downloads corefarm from the
coordinator, checks it, and joins:

.. code-block:: console

   $ curl -fsS http://HOST:7680/install.sh | sh -s CODE

.. code-block:: powershell

   irm http://HOST:7680/install.ps1 | iex; corefarm-join CODE

``HOST`` is the coordinator's machine, and ``CODE`` is the join code. The dialog
puts both into the command.

* Run it as your own user, without ``sudo``. It asks for the password itself.
* The machine is set up as **helper** (it runs build jobs) and as **initiator**
  (it sends its builds to the farm). You can switch both roles in the web UI,
  without a command on the machine; see :ref:`machine-dialog`.
* If you have a ``~/.config/corefarm/config.toml`` already, it is kept.
* A code is for one machine. Open the dialog again for the next one.
* All initiators added this way share one certificate. A machine can also get
  :ref:`its own <issue-certs>`.
* More options go to the setup script, for example ``--slots 8``.
* In a farm without TLS, the command has the coordinator's address instead of a
  code.

If a machine can't open the web UI, copy the package to it and run the setup
script there: ``sudo ./setup.sh --yes --helper --join CODE``.

The web UI also has this documentation, under ``/docs/`` and without a login.

So you only download corefarm once, for the coordinator. Its setup stores the
packages in ``state/downloads`` (Windows: ``C:\ProgramData\corefarm\downloads``).

The archives for a single system (``corefarm-<version>-<target>``) have the same
setup script. A coordinator set up from one only offers that system.

The key of the farm CA stays in the ``ca`` directory, readable by
administrators only. Make a backup of it.

Every answer is also an option, for example for scripts:

.. code-block:: console

   $ sudo ./setup.sh --yes --coordinator --helper --slots 12 --password-file FILE
   $ sudo ./setup.sh --yes --helper --join CODE

.. code-block:: doscon

   > setup.cmd -Yes -Helper -Join CODE

.. _upgrade:

To **upgrade** a helper or an initiator, run:

.. code-block:: console

   $ /opt/corefarm/corefarm upgrade

It gets the newest version from your coordinator. This uses the certificate of the
machine. In a farm without TLS, nothing proves who sent the file.

On the coordinator, or without one, download the new package first:

.. code-block:: console

   $ /opt/corefarm/corefarm upgrade corefarm-<version>-all-systems.tar.gz

Older versions of ``corefarm`` always need the file.

It replaces the programs and restarts the services. Config, certificates and
state are kept. It works on every machine with a setup from an archive: the
coordinator, helpers and initiators. The package for the machine's own system
works, too. On the coordinator, it also replaces the packages for other machines.
Running the setup script of the new archive again does the same.

``--uninstall`` (``-Uninstall``) removes the services. All
options: ``./setup.sh --help`` or ``powershell Get-Help .\setup.ps1 -Detailed``.

.. _archives:

Without the setup script
^^^^^^^^^^^^^^^^^^^^^^^^

A build container, for example, only needs the programs. Unpack the archive for
its system and put them on the ``PATH``:

.. code-block:: console

   $ sha256sum --check --ignore-missing SHA256SUMS
   $ tar xf corefarm-<version>-x86_64-unknown-linux-musl.tar.gz
   $ sudo install corefarm-<version>-x86_64-unknown-linux-musl/corefarm* /usr/local/bin/

The Linux archives also have the systemd units (``systemd/``) and an example
config file (``config.toml.example``). See :doc:`configuration/services`.

.. _windows-service-install:

Windows services
^^^^^^^^^^^^^^^^

The easiest way is the :ref:`setup script <setup-script>`. For services it
uses ``install-service.ps1``, which you can also run alone, in an elevated
PowerShell. It asks nothing and creates no certificates:

.. code-block:: doscon

   > powershell -ExecutionPolicy Bypass -File .\install-service.ps1 -Helper
   > powershell -ExecutionPolicy Bypass -File .\install-service.ps1 -Coordinator -OpenFirewall

It

* copies the binaries to ``C:\Program Files\corefarm`` and adds that to the
  system ``PATH``,
* creates ``C:\ProgramData\corefarm`` with a config file, the helper's work
  directory and a log directory, readable only by Administrators, SYSTEM and
  the service account,
* registers the service(s) with ``corefarm-helper service install`` (see
  :ref:`helper-windows-service`): started with Windows, running as
  ``NT AUTHORITY\LocalService``, restarted on failure, and starts them.

``-OpenFirewall`` allows inbound TCP 7700 (helper) or 7690 (coordinator),
``-NoStart`` only registers the services, and ``-Uninstall`` removes them.
Edit ``C:\ProgramData\corefarm\config.toml`` (at least ``listen`` and
``tls`` in ``[helper]``) and restart the service:

.. code-block:: doscon

   > notepad C:\ProgramData\corefarm\config.toml
   > powershell Restart-Service corefarm-helper
   > corefarm-helper status

There is no MSI installer yet.

.. _from-source:

From source
-----------

You need Rust 1.85 or newer and, on Linux, a C compiler (for the interception
library embedded in ``corefarm``).

.. code-block:: console

   $ git clone https://github.com/thorsten-klein/corefarm.git
   $ cd corefarm
   $ cargo build --release
   $ ls target/release/corefarm*

To install into ``~/.cargo/bin``:

.. code-block:: console

   $ cargo install --path crates/corefarm
   $ cargo install --path crates/corefarmd
   $ cargo install --path crates/corefarm-helper
   $ cargo install --path crates/coordinator

.. _sandbox-requirements:

Sandbox requirements (Linux helpers)
------------------------------------

Exec mode lets helpers run jobs without any toolchain installed. It needs:

* Linux 5.11 or newer (unprivileged overlayfs),
* unprivileged user namespaces,
* ``/dev/fuse`` readable and writable by the helper's user (the default on
  most distributions; no ``fusermount`` needed),
* a helper running as a **normal user**. The helper refuses to sandbox jobs
  as root.
* network namespaces inside the user namespace, for
  :ref:`network isolation <network-isolation>` (available wherever user
  namespaces are, unless a seccomp profile forbids them).

The helper checks all of this at startup:

.. code-block:: text

   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, network: isolated, tls: yes)

If something is missing, it says why and accepts compile-mode jobs only:

.. code-block:: text

   [corefarm-helper] exec jobs disabled: unshare(user, mount): Operation not permitted (os error 1)
   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: no, network: isolated, tls: yes)

Common fixes:

Ubuntu 23.10 and newer
   AppArmor restricts unprivileged user namespaces by default:

   .. code-block:: console

      $ sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
      $ echo kernel.apparmor_restrict_unprivileged_userns=0 | sudo tee /etc/sysctl.d/60-corefarm.conf

Debian before 11, some hardened kernels
   .. code-block:: console

      $ sudo sysctl -w kernel.unprivileged_userns_clone=1

Containers
   Docker's default seccomp profile blocks ``unshare`` and mounting. Run
   helpers directly on the host, or give the container ``--device /dev/fuse``
   and a seccomp/AppArmor profile that allows user namespaces.

macOS and Windows helpers
   Exec mode is not available; these helpers serve compile-mode jobs.

Compilers for compile mode
--------------------------

Helpers only need a compiler for compile mode (macOS and Windows initiators,
mixed-OS pools, helpers without sandbox). Then they need either

* the **same compiler and version** as the initiator (``gcc-13`` for
  ``gcc-13``), or
* **clang**, if the initiator also uses clang. clang compiles for any
  initiator's target with ``--target``, without target headers or SDK,
  because the source arrives preprocessed.

On Windows, clang and MinGW gcc are supported; MSVC ``cl.exe`` is not.

Upgrading
---------

Initiators, helpers and the coordinator check the protocol version when they
connect. A helper with a different protocol version is reported in
``corefarmd``'s log and not used, and the coordinator rejects helpers and
initiators of another version, so upgrade all machines together.

When upgrading from a version before milestone M4 with TLS, create new
certificates with ``corefarm certs init``: helpers now also need their
certificate to connect to a coordinator, which older helper certificates
don't allow. See :ref:`regenerate-certs`.
