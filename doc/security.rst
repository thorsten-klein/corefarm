Security
========

corefarm runs code from one machine on another, so it pays to know what is
protected and what isn't.

.. warning::

   Without ``--tls``, anyone who can reach a helper's port can submit jobs,
   and anyone on the network path can read and change the traffic. Use
   ``--tls`` on any network you don't fully trust.

   Helpers are trusted to return correct results: a malicious helper can
   return malicious object files. Only add helpers you control.

Mutual TLS
----------

With TLS, helpers, initiators and the coordinator authenticate each other
with certificates issued by your own *farm CA*, and all traffic is encrypted.
``corefarm certs`` manages that CA: one certificate per person, CI runner or
helper, join bundles for newcomers, and revocation.

1. Create the CA once, on a machine you trust:

   .. code-block:: console

      $ /opt/corefarm/corefarm certs init ~/corefarm-ca
      $ ls ~/corefarm-ca
      ca.key  ca.pem  helper.key  helper.pem  initiator.key  initiator.pem  issued

   ``init`` (also available as ``corefarmd gen-certs DIR``) creates the CA
   plus a first helper certificate (name ``helper``) and a first initiator
   certificate (name ``initiator``). It refuses to overwrite existing files,
   and keys are created with mode ``0600``. Keep ``ca.key`` in a safe place,
   off the helpers: whoever has it can issue certificates the farm trusts.

2. Copy files to each machine:

   .. list-table::
      :header-rows: 1

      * - Machine
        - Needs
      * - helpers
        - ``ca.pem``, ``helper.pem``, ``helper.key``
      * - coordinator, HTTPS cache server
        - ``ca.pem``, ``helper.pem``, ``helper.key``
      * - initiators
        - ``ca.pem``, ``initiator.pem``, ``initiator.key``: better one
          certificate per person, see :ref:`issue-certs`

3. Start everything with ``--tls DIR``:

   .. code-block:: console

      $ /opt/corefarm/corefarm-helper --listen 0.0.0.0:7700 --tls /etc/corefarm/tls
      $ /opt/corefarm/corefarmd --helper buildbox1:7700=16 --tls ~/.config/corefarm/tls
      $ /opt/corefarm/corefarm-coordinator --tls /etc/corefarm/tls     # if you use one

A helper started with ``--tls`` only accepts TLS connections whose client
certificate was issued by the same CA and is not revoked. A daemon started
with ``--tls`` only talks to helpers presenting a certificate from that CA. A
daemon without ``--tls`` cannot use a TLS helper; its jobs fall back to local.

Helper certificates always carry the name ``corefarm-helper``, which corefarm
clients verify instead of the address, so the same ``helper.pem`` works on
every helper, under any host name or IP address.

The coordinator works the same way: with ``--tls`` it presents the helper
certificate and only accepts helpers and initiators with a certificate from
the farm CA. Helpers and daemons use their own ``--tls`` directory for the
coordinator connection too, so either the whole farm uses TLS or none of it.

.. _issue-certs:

One certificate per person, CI runner and helper
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Sharing the first ``initiator.pem`` works, but then nobody can tell who sent a
job, and one leaked key means replacing it everywhere. Issue a certificate
per user instead; each has its own name (CN):

.. code-block:: console

   $ /opt/corefarm/corefarm certs issue --ca ~/corefarm-ca --role initiator --name alice
   wrote /home/me/corefarm-ca/alice/ca.pem
   wrote /home/me/corefarm-ca/alice/initiator.pem
   wrote /home/me/corefarm-ca/alice/initiator.key
   name:        alice
   role:        initiator
   expires:     2029-12-27 (1095 days)
   fingerprint: 3f9c...

The output directory (``--out DIR``, default ``CA-DIR/NAME``) is a complete
TLS directory for ``corefarmd --tls``. Helpers log who sent each job, and
the coordinator logs the certificate of every helper and initiator that
connects:

.. code-block:: text

   [corefarm-helper] alice (initiator) 10.0.0.23:51234 compile src/a.c exit=0 412ms
   [coordinator] 10.0.0.23:40112: certificate alice (initiator)

Helpers can get their own certificates too (``--role helper --name
buildbox1``). Helper certificates may list extra DNS names and IP addresses
with ``--san``, so standard HTTPS clients such as ``curl`` or a browser accept
the cache server or coordinator under its real name:

.. code-block:: console

   $ /opt/corefarm/corefarm certs issue --ca ~/corefarm-ca --role helper --name cache \
         --san cache.example.com --san 10.0.0.5
   $ curl --cacert ~/corefarm-ca/ca.pem https://cache.example.com:7710/health
   ok

``--days N`` sets the validity (default: 1095 days; the CA itself is valid
for ten years). ``corefarm certs show FILE`` prints name, role, expiry, names
and fingerprint of any certificate.

.. _join-codes:

Join codes
~~~~~~~~~~

With a coordinator you don't have to copy certificates. A new machine gets
them from the coordinator, with a *join code*. Create one on the
coordinator's machine:

.. code-block:: console

   $ sudo /opt/corefarm/corefarm certs invite --helper-machine
   $ sudo /opt/corefarm/corefarm certs invite --name bob

* A **helper** code works for 24 hours, on any number of machines. Paste it
  into the :ref:`setup script <setup-script>`.
* A **developer** code (``--name``) works once, within 24 hours. The machine can
  become a helper and an initiator with it. With ``--initiator-only`` it can't
  become a helper.

``--hours N`` changes how long a code is valid. Without the setup script, also
give ``--ca DIR``, ``--coordinator HOST:PORT`` and ``--join-dir DIR`` the first
time. ``DIR`` is ``join`` next to the coordinator's
:option:`--state <corefarm-coordinator --state>` file.

How it is protected:

* The code has a random secret. Without it, the coordinator hands out nothing.
* The code also has the fingerprint of the farm CA. The new machine checks it
  before it sends the secret, so nobody in between can pose as the
  coordinator.
* The coordinator stores only a hash of the secret. An unused developer code
  keeps that developer's private key there until the code is used or expires.
* The coordinator never needs ``ca.key``. Only an administrator of its machine can
  create codes with a certificate of their own (``--name``).
* *Add a machine* in the web UI creates codes for one machine, as helper and
  initiator. All these initiators share one certificate, ``web-ui``. The setup
  script puts it into the ``initiator`` directory of the coordinator's TLS
  directory. Without this directory, the web UI only creates helper codes. To
  replace the certificate, revoke it, delete the directory and run the setup
  script again.
* With a login, *Add a machine* needs the
  ``admin`` role. Without a login, it only works over ``127.0.0.1``. Then every
  user of the coordinator's machine can do it. Use
  :option:`--users <corefarm-coordinator --users>` if you don't trust them all.
* The web UI has no HTTPS. In a network you don't trust, somebody in between
  could change the install script. Then open the web UI through an HTTPS proxy, or
  copy the archive yourself and check it.
* It uses the normal port (7690). All other connections still need a
  certificate.

* The new machine tells the coordinator its name. This only adds it to the
  list. It can't change the settings of a machine.

A code is a secret like a password: whoever has it can join the farm. Every
join is in the coordinator's log and in the audit log. To take back a code
early, delete the files in the ``join`` directory.

.. _join-password:

Joining with the password
~~~~~~~~~~~~~~~~~~~~~~~~~

If the web UI has a login, an admin's password is enough to add a helper. Give
the setup script ``HOST:7690`` instead of a code, and then the password. For a
initiator you still need a join code.

* The password is never sent. The new machine only proves that it knows it.
  The coordinator proves the same, so nobody can pose as the coordinator.
* The proof only works for this one TLS connection. Somebody in between can't
  pass it on, but could try to guess the password from it. Use a long password.
* The coordinator checks one password at a time. After a wrong one it waits a
  second.
* The coordinator only stores a salted PBKDF2-SHA256 hash (600,000 rounds).
  Plain MD5, SHA-1 or SHA-256 hashes would be too easy to crack.

.. _join-bundle:

Join bundles
~~~~~~~~~~~~

Without a coordinator, or for machines that can't reach it, use a file.

A *join bundle* is everything a new colleague or a CI pipeline needs, in one
file: their own initiator certificate, the CA certificate and a ready
configuration.

.. code-block:: console

   $ /opt/corefarm/corefarm certs bundle --ca ~/corefarm-ca --name bob \
         --coordinator coord.example.com:7690 --cache https://cache.example.com:7710
   wrote bob.tar (certificate "bob", expires 2029-12-27)

Options: ``-o OUT`` (default ``NAME.tar``; a name not ending in ``.tar``
makes a directory instead), ``--coordinator HOST:PORT`` and ``--helper
HOST:PORT[=SLOTS]`` (repeatable), ``--cache URL`` and ``--days N``. The
bundle contains a private key: hand it over like a password.

Layout (files at the root of the archive):

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - File
     - Content
   * - ``ca.pem``
     - the farm CA certificate
   * - ``initiator.pem``
     - the certificate issued for ``NAME``
   * - ``initiator.key``
     - its private key (mode ``0600`` in the archive)
   * - ``config.toml``
     - a :doc:`configuration file <configuration/config-file>` with
       ``[daemon] tls = "~/.config/corefarm/tls"`` and, as given,
       ``coordinator``, ``helpers`` and ``[cache] remote``

``corefarm init --join bob.tar`` installs a bundle: the three PEM files go
to ``~/.config/corefarm/tls`` and ``config.toml`` to
``~/.config/corefarm/config.toml``, with ``tls`` pointing at the directory
actually used. By hand:

.. code-block:: console

   $ mkdir -p -m 700 ~/.config/corefarm/tls
   $ tar -xf bob.tar -C ~/.config/corefarm/tls ca.pem initiator.pem initiator.key
   $ tar -xOf bob.tar config.toml > ~/.config/corefarm/config.toml

.. _revoke-certs:

Listing and revoking certificates
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The CA keeps a copy of every certificate it issues in ``CA-DIR/issued``:

.. code-block:: console

   $ /opt/corefarm/corefarm certs list ~/corefarm-ca
   NAME                     ROLE       EXPIRES     FINGERPRINT        SERIAL               STATUS
   alice                    initiator  2029-12-27  3f9c0a1b2c3d4e5f   5a1f...              valid
   bob                      initiator  2029-12-27  77e1d2c3b4a59687   4c2e...              valid
   helper                   helper     2029-12-27  0b8a7c6d5e4f3a2b   6d90...              valid
   initiator                initiator  2029-12-27  c1d2e3f4a5b6c7d8   41aa...              valid

When a laptop is lost or someone leaves, revoke their certificates:

.. code-block:: console

   $ /opt/corefarm/corefarm certs revoke --ca ~/corefarm-ca bob

This revokes every certificate named ``bob`` (or, given a fingerprint or its
first 8+ hex digits, just that one) by appending its SHA-256 fingerprint to
``CA-DIR/revoked.txt``. Copy that file into the TLS directory of every
helper, coordinator and HTTPS cache server, or point their ``--revoked FILE``
option (``revoked`` key in the config file) at a shared copy. Servers read
the file again whenever it changes, so the revocation takes effect with the
next connection, without a restart: a revoked certificate fails the TLS
handshake. Initiators also refuse helpers whose certificate is listed in the
``revoked.txt`` of their own TLS directory.

``revoked.txt`` has one fingerprint per line; ``#`` starts a comment, and
``AB:CD:...`` as printed by ``openssl x509 -fingerprint -sha256`` works too.
A server refuses to start with a malformed file; if a running server finds a
malformed update, it keeps the previous list and logs a warning. Sessions
are never resumed, so a revoked client can't keep using an old TLS session.

Rotating certificates
~~~~~~~~~~~~~~~~~~~~~

Certificates expire (``certs list`` shows ``expires in N days`` for the last
30 days). To replace one, issue a new certificate under the same name into a
new directory, roll it out, then revoke the old one by its fingerprint:

.. code-block:: console

   $ /opt/corefarm/corefarm certs issue --ca ~/corefarm-ca --role helper --name helper --out helper-2029
   $ # ... install helper-2029 on the helpers ...
   $ /opt/corefarm/corefarm certs revoke --ca ~/corefarm-ca 0b8a7c6d

Replacing the CA itself means a new ``certs init`` in a new directory and new
certificates for every machine, since certificates of two CAs don't trust
each other.

.. _regenerate-certs:

Certificates from before M4
~~~~~~~~~~~~~~~~~~~~~~~~~~~

Helpers now also act as TLS *clients* when they connect to a coordinator, so
the helper certificate must allow client authentication. Certificates made
by ``corefarmd gen-certs`` before milestone M4 only allow server use: helpers
with such a certificate fail to register with a TLS coordinator. They still
work with static ``--helper`` lists.

Create a new set in a new directory and distribute it to all machines
(``certs init`` never overwrites files, and certificates from the old and new
CA don't trust each other):

.. code-block:: console

   $ /opt/corefarm/corefarm certs init ~/corefarm-tls-new

.. _export-policy:

What a sandboxed job can read
-----------------------------

In exec mode, ``corefarmd`` serves files from your machine to the helper. It
only serves:

* system directories: ``/usr``, ``/bin``, ``/sbin``, ``/lib``, ``/lib32``,
  ``/lib64``, ``/libx32``, ``/opt``, ``/nix/store``, ``/etc/alternatives``,
  ``/etc/ld.so.cache``, ``/etc/ld.so.conf``, ``/etc/ld.so.conf.d``,
  ``/etc/locale.alias``,
* the job's :ref:`project <project-root>`,
* the installation of the compiler the job runs (``[daemon]
  auto_export_toolchain``, on by default), see below,
* directories given with :option:`corefarmd --export` or ``[daemon]
  exports``, and those the build adds with ``corefarm run --export`` or
  :envvar:`COREFARM_EXPORT` (they reach ``corefarmd`` through its private
  socket, so only from your own user).

**The compiler's installation.** When an exec job runs a compiler (by file
name: ``gcc``, ``arm-none-eabi-g++``, ``clang-18``, ...), ``corefarmd`` also
serves:

* the program as called, and each symlink on the way to the real file;
* its installation prefix: the nearest parent of the real file's directory
  (up to four levels) that holds ``bin/`` plus ``lib/``, ``lib64/``,
  ``libexec/`` or ``include/``; failing that, the parent of a ``bin/``
  directory holding the compiler (``~/sdk-1.0/arm-none-eabi/bin/arm-none-eabi-gcc``
  → ``~/sdk-1.0/arm-none-eabi``);
* the directories the compiler names itself: ``-print-sysroot``, and the
  ``install:`` and ``programs:`` lines of ``-print-search-dirs``.

Of these, only directories owned by you or by root are served, never ``/``,
your home directory or its parents, nor ``/etc``, ``/var``, ``/tmp``,
``/home`` and similar top-level directories. ``corefarmd`` logs what it
exports the first time it sees a compiler:

.. code-block:: text

   [corefarmd] toolchain /home/me/sdk-1.0/arm-none-eabi/bin/arm-none-eabi-gcc: exporting /home/me/sdk-1.0/arm-none-eabi, /usr/lib/gcc/x86_64-linux-gnu/12

Toolchain directories are treated like system directories while the daemon
runs: helpers may cache their metadata. Restart ``corefarmd`` after changing
a toolchain in place.

Parent directories of these (such as ``/home/me`` above a project in
``/home/me/src/app``) can be listed so paths resolve, but their other entries
are hidden.

Everything else, such as the rest of your home directory, ``~/.ssh`` or
``/etc/shadow``, is never sent. When a job touches an *existing* file outside
these directories, its remote result is discarded and the job runs locally:

.. code-block:: text

   [corefarmd] fallback src/a.c: job used /home/me/.local/include/x.h, which is not exported; add `exports = ["~/.local"]` to [daemon] in /home/me/.config/corefarm/config.toml and restart corefarmd, or build with `corefarm run --export ~/.local`

Looking up names that *don't* exist is harmless and keeps the job remote. That
matters for search paths: a compiler probing ``-I`` directories for a header,
or a shell searching ``$PATH`` entries in your home directory, doesn't make the
job fall back unless it actually finds something there.

What a sandboxed job can write
------------------------------

Only files inside the project are applied on the initiator. A job that writes
elsewhere (``-o ../out.o``, a cache in your home directory) runs locally
instead. A job whose arguments point into ``/tmp`` or ``/dev/shm`` runs
locally right away, because those are private to the sandbox and a file
written there would be lost. (If the project itself is under ``/tmp``, that's
fine.)

Environment
-----------

Jobs carry your environment so tools behave as they do locally, except for
variables that look like secrets: names containing ``TOKEN``, ``SECRET``,
``PASSWORD``, ``PASSWD``, ``CREDENTIAL``, ``API_KEY`` or ``PRIVATE``, plus
``SSH_AUTH_SOCK``, ``GPG_AGENT_INFO``, ``LD_PRELOAD``, ``LD_AUDIT`` and all
``COREFARM_*`` variables.

On the helper
-------------

Each exec-mode job runs

* as the helper's (unprivileged) user, in a new user and mount namespace,
* with ``no_new_privs`` (no setuid escalation) and killed when the helper dies,
* with a read-only view of the initiator's exported files, a throwaway overlay
  for writes, and its own ``/tmp``,
* in its own network namespace (see below),
* with a time limit (``--timeout``).

Not isolated yet: ``/dev``, ``/proc`` and ``/sys``, which are the helper's.
Run helpers under a dedicated user account.

.. _network-isolation:

Network isolation
~~~~~~~~~~~~~~~~~

By default every exec-mode job gets a network namespace of its own in which
only the loopback interface is up. Tools that talk to themselves over
``127.0.0.1`` keep working, but a job can't reach the helper's network, the
internet, or services listening on the helper's own loopback (a database, a
local proxy, the helper's own port). Abstract Unix sockets are per network
namespace too, so those of the helper's desktop session are out of reach.

A job gets the helper's network only when **both** sides agree:

* the initiator asks for it, for all its jobs (:option:`corefarmd
  --allow-network`, ``[daemon] allow_network``) or for one command
  (:envvar:`COREFARM_ALLOW_NETWORK`), **and**
* the helper permits it (:option:`corefarm-helper --allow-network`,
  ``[helper] allow_network``).

The helper always has the last word: without its permission, requests are
ignored and the job runs isolated. Only allow the network on helpers whose
network a farm member may use, and keep in mind that such jobs can reach
whatever the helper's machine can.

The helper checks at startup that it can create network namespaces. If it
can't, it fails closed: a job that should be isolated is never run without
isolation. A helper without :option:`corefarm-helper --allow-network` then
disables exec mode entirely (``sandbox: no``, compile mode still works); one
with it runs only the jobs whose initiator asked for the network and rejects
the others, which then run locally. See :ref:`troubleshoot-netns`.

Compile-mode jobs run only known compiler names and refuse plugin, spec,
wrapper and output-path flags. Each runs in its own scratch directory.

Coordinator
-----------

* Without ``--tls``, anyone who can reach the coordinator's port can register
  a helper, which initiators then send jobs to, or read the list of helpers.
  Use ``--tls`` on any network you don't fully trust.
* Without ``--users``, the web UI and JSON API have **no login**. They
  listen on loopback (``127.0.0.1:7680``) by default, and the coordinator
  warns when told to listen elsewhere without ``--users``. Reach the UI
  through an SSH tunnel, or put it behind a reverse proxy that authenticates
  users.
* With ``--users FILE``, every page and API call needs a login: users sign in
  on ``/login`` and get a session cookie; scripts send an API token as
  ``Authorization: Bearer <token>``. Users and tokens have the role
  ``admin`` (may change settings) or ``viewer`` (read only). See
  :ref:`coordinator-login`.

  * Passwords are stored as salted PBKDF2-HMAC-SHA256 hashes (600,000
    iterations) made by ``corefarm-coordinator hash-password``; plain-text
    passwords in the file are refused.
  * API tokens are random 256-bit values made by
    ``corefarm-coordinator gen-token``; the file only holds their SHA-256.
  * Session cookies are random 256-bit values, ``HttpOnly`` and
    ``SameSite=Strict``, and expire after 12 hours or on sign-out. They are
    kept in memory, so a restart signs everybody out.
  * A failed sign-in is answered after a one-second delay, which slows down
    password guessing; there is no lockout.
  * The UI speaks plain HTTP. On a network you don't trust, put it behind a
    reverse proxy with HTTPS, or the password and cookie can be read on the
    way.

* Every settings change (helpers, initiators, farm settings) and every
  autoscale command is recorded in the audit log with who, what and when.
* Changing requests (``POST``) from a browser session must carry the header
  ``X-Corefarm: 1``.
  Browsers don't send custom headers to another site without the server's
  permission (a CORS preflight, which the coordinator never approves), so a
  malicious web page you visit can't change farm settings through your
  browser. The UI is also served with headers that forbid framing it in
  other pages.
* The coordinator only hands out helper addresses and settings; jobs and
  files never pass through it.
* The ``scale_up`` and ``scale_down`` commands run as the coordinator's user
  with the coordinator's environment. Only the configuration file and the
  command line set them, never the UI or API.

Result cache
------------

The :doc:`result cache <cache>` is a directory of object files that end up in
your builds. Keep it private (the default is in your home directory). Anyone
who can write to a shared cache directory can plant object files in the
builds of everyone using it.

On the initiator
----------------

* ``corefarm-helper`` listens on loopback unless told otherwise, and warns
  when it listens elsewhere without TLS.
* On Unix, ``corefarmd``'s socket is created with mode ``0600``, so only your
  user can submit jobs.
* On Windows, ``corefarmd`` only binds loopback, but any local user can
  connect to it.

Reporting vulnerabilities
-------------------------

Please report security problems privately through
`GitHub security advisories <https://github.com/thorsten-klein/corefarm/security/advisories/new>`_.
