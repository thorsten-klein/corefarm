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

Prebuilt binaries
-----------------

Download the archive for your platform from the
`releases page <https://github.com/thorsten-klein/corefarm/releases>`_:

.. list-table::
   :header-rows: 1

   * - Platform
     - Archive
   * - Linux x86_64 (static)
     - ``corefarm-<version>-x86_64-unknown-linux-musl.tar.gz``
   * - Linux aarch64 (static)
     - ``corefarm-<version>-aarch64-unknown-linux-musl.tar.gz``
   * - Windows x86_64
     - ``corefarm-<version>-x86_64-pc-windows-msvc.zip``

Each archive contains all four binaries. There are no macOS archives for
now; on macOS, build :ref:`from source <from-source>`. Put the binaries on your
``PATH``:

.. code-block:: console

   $ tar xf corefarm-<version>-x86_64-unknown-linux-musl.tar.gz
   $ sudo install corefarm-<version>-x86_64-unknown-linux-musl/corefarm* /usr/local/bin/

Builds of the ``develop`` branch are attached to each run of the *Build*
workflow on GitHub Actions.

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
certificates with ``corefarmd gen-certs``: helpers now also need their
certificate to connect to a coordinator, which older helper certificates
don't allow. See :ref:`regenerate-certs`.
