corefarm-helper
===============

.. program:: corefarm-helper

The helper daemon. Run it on every machine that donates CPU cores, as a
dedicated unprivileged user.

.. code-block:: text

   corefarm-helper [OPTIONS]

Options
-------

.. option:: --listen ADDR

   TCP address to listen on. Default: ``127.0.0.1:7700`` (loopback only).
   Use ``0.0.0.0:7700`` to accept initiators from the network, together with
   :option:`--tls`.

.. option:: --slots N

   Jobs to run at once; further jobs queue. Default: the number of CPUs.
   This is how many cores the machine donates. Lower it on workstations whose
   users should not notice the farm.

.. option:: --workdir DIR

   Scratch space for jobs, and the content cache (``DIR/cas``). Default:
   ``$TMPDIR/corefarm-helper``. Put it on a fast local disk. The content
   cache persists across restarts.

.. option:: --cache-size MB

   Size limit of the content cache. When the cache grows beyond it, the least
   recently used files are evicted (down to 80 %). Default: 10240 (10 GiB).
   A toolchain for one compiler version needs about 100–300 MB.

.. option:: --tls DIR

   Require mutual TLS, with ``DIR/ca.pem``, ``DIR/helper.pem`` and
   ``DIR/helper.key``. Plain connections are refused. See
   :doc:`../security`.

.. option:: --timeout SECS

   Longest run time of one job. Longer jobs are killed. Default: 600.

.. option:: --no-sandbox

   Never run exec-mode jobs; accept compile-mode jobs only.

.. option:: -h, --help

   Show usage.

.. option:: -V, --version

   Show the version.

Startup
-------

At startup the helper probes whether it can sandbox jobs (see
:ref:`sandbox-requirements`) and prints one summary line:

.. code-block:: text

   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, tls: yes)

It then logs one line per job:

.. code-block:: text

   [corefarm-helper] 10.0.0.5:50412 exec cc src/parser.c exit=0 outputs=3 340ms
   [corefarm-helper] 10.0.0.7:41210 compile src/lexer.c exit=0 298ms

Disk usage
----------

* ``DIR/cas``: the content cache, bounded by :option:`--cache-size`.
* ``DIR/job-*``, ``DIR/sandbox-*``: one scratch directory per running job,
  removed afterwards.

Several initiators
------------------

A helper serves any number of initiators. It doesn't know about their slot
settings: when more jobs arrive than :option:`--slots` allows, they wait in
the helper. Files are cached by content, so initiators with the same
toolchain share cache entries.
