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

With TLS, helpers and initiators authenticate each other with certificates
issued by your own *farm CA*, and all traffic is encrypted.

1. Create the CA and certificates once, on any machine:

   .. code-block:: console

      $ corefarmd gen-certs ~/corefarm-tls
      $ ls ~/corefarm-tls
      ca.key  ca.pem  helper.key  helper.pem  initiator.key  initiator.pem

   ``gen-certs`` refuses to overwrite existing files. Keys are created with
   mode ``0600``.

2. Copy files to each machine. Keep ``ca.key`` in a safe place, off the
   helpers; it's only needed to issue more certificates.

   .. list-table::
      :header-rows: 1

      * - Machine
        - Needs
      * - helpers
        - ``ca.pem``, ``helper.pem``, ``helper.key``
      * - initiators
        - ``ca.pem``, ``initiator.pem``, ``initiator.key``

3. Start everything with ``--tls DIR``:

   .. code-block:: console

      $ corefarm-helper --listen 0.0.0.0:7700 --tls /etc/corefarm/tls
      $ corefarmd --helper buildbox1:7700=16 --tls ~/.config/corefarm/tls

A helper started with ``--tls`` only accepts TLS connections whose client
certificate was issued by the same CA. A daemon started with ``--tls`` only
talks to helpers presenting a certificate from that CA. A daemon without
``--tls`` cannot use a TLS helper; its jobs fall back to local.

Certificates are tied to the CA, not to host names, so the same
``helper.pem`` works on every helper.

.. _export-policy:

What a sandboxed job can read
-----------------------------

In exec mode, ``corefarmd`` serves files from your machine to the helper. It
only serves:

* system directories: ``/usr``, ``/bin``, ``/sbin``, ``/lib``, ``/lib32``,
  ``/lib64``, ``/libx32``, ``/opt``, ``/nix/store``, ``/etc/alternatives``,
  ``/etc/ld.so.cache``, ``/etc/ld.so.conf``, ``/etc/ld.so.conf.d``,
* the job's :ref:`project <project-root>`,
* directories given with :option:`corefarmd --export`.

Parent directories of these (such as ``/home/me`` above a project in
``/home/me/src/app``) can be listed so paths resolve, but their other entries
are hidden.

Everything else, such as the rest of your home directory, ``~/.ssh`` or
``/etc/shadow``, is never sent. When a job touches an *existing* file outside
these directories, its remote result is discarded and the job runs locally:

.. code-block:: text

   [corefarmd] fallback src/a.c: job used /home/me/.local/include/x.h, which is not exported (add --export to allow it)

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
* with a time limit (``--timeout``).

Not isolated yet: the network, and ``/dev``, ``/proc`` and ``/sys``, which are
the helper's. Run helpers under a dedicated user account.

Compile-mode jobs run only known compiler names and refuse plugin, spec,
wrapper and output-path flags. Each runs in its own scratch directory.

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
