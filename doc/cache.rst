Result cache
============

The result cache keeps the object file of every successful compile. When the
same compile comes up again (after ``make clean``, on another branch, in a
second checkout), corefarm writes the stored object file instead of
compiling, on your machine and in a fraction of the time.

The cache is off by default. It works with or without ``corefarmd`` and
helpers: the lookup happens in ``corefarm`` before a job is scheduled, so a
hit never takes a slot.

A team can add a :ref:`shared cache server <shared-cache>`: CI fills it,
and developers get hits for code they have never compiled themselves.

Enabling it
-----------

Set :envvar:`COREFARM_CACHE` for your builds:

.. code-block:: console

   $ COREFARM_CACHE=1 corefarm run -- make -j64
   $ COREFARM_CACHE=1 make -j64 CC="corefarm gcc" CXX="corefarm g++"

or switch it on for good in the :doc:`configuration file <configuration/config-file>`:

.. code-block:: toml

   [cache]
   enabled = true
   # dir = "/home/me/.cache/corefarm/results"
   # size_mb = 5120

``COREFARM_CACHE=0`` switches it off for one build even if the file enables
it. Configuring a :ref:`shared cache <shared-cache>` switches the cache on as
well, unless ``COREFARM_CACHE=0`` or ``enabled = false`` says otherwise.

.. list-table::
   :header-rows: 1
   :widths: 25 25 50

   * - Variable
     - ``[cache]`` key
     - Meaning
   * - :envvar:`COREFARM_CACHE`
     - ``enabled``
     - On when set to anything but ``0`` or empty. Default: off.
   * - :envvar:`COREFARM_CACHE_DIR`
     - ``dir``
     - Cache directory. Default: ``$XDG_CACHE_HOME/corefarm/results``, else
       ``~/.cache/corefarm/results`` (Windows:
       ``%LOCALAPPDATA%\corefarm\results``).
   * - :envvar:`COREFARM_CACHE_SIZE`
     - ``size_mb``
     - Size limit in MB. Default: 5120.

When the cache grows beyond its limit, the least recently used entries are
removed until it is at 80 % of the limit. The check runs on about one store
in 64, so the cache can briefly exceed the limit.

What is cached
--------------

* Compiles that corefarm could distribute: gcc and clang (and their versioned
  or cross-prefixed names) with ``-c``, a C or C++ source and none of the
  options that make a compile local-only (``-E``, ``-S``, ``-x``, ``@file``,
  ``-save-temps``, ``-march=native``, ...; see :doc:`concepts`).
* MSVC compiles (``cl``, ``clang-cl``) that corefarm could distribute, with
  their own key; see :doc:`examples/visual-studio`.
* Only successful compiles (exit code 0). Failed compiles always run again.
* The object file plus the compiler's stdout and stderr, so warnings show up
  again on a hit.

Dependency files (``-MD``, ``-MMD``) are written by the local preprocessing
step on every run, so they are up to date on hits too.

Each hit is reported to ``corefarmd`` (when it runs), which logs
``[corefarmd] cached src/main.c`` and counts it in the coordinator's build
monitor.

.. note::

   To compute the key, corefarm preprocesses every cacheable compile on your
   machine, also in exec mode, where it otherwise wouldn't. That costs some
   initiator CPU on misses. In compile mode, the preprocessed source is
   reused for the remote compile.

The cache key
-------------

A cache entry is found by a hash of everything that determines the object
file, in the style of ccache's preprocessor mode:

* the cache format version,
* the **compiler identity**: a hash of the compiler binary (as found in
  ``PATH``) and the output of ``<compiler> --version`` (with any
  ``--target`` option), so a compiler update or a different target never
  hits old entries,
* the **language** (C or C++),
* the **compile options** that aren't preprocessor options, in order:
  ``-O2``, ``-g``, ``-W...``, ``-f...``, ``-std=...`` and so on. Preprocessor
  options (``-I``, ``-D``, ``-include``, ``-MF``, ...) and the source and
  output paths are left out: their effect is in the preprocessed source,
* the **working directory**, only when debug info records it: with ``-g``
  (other than ``-g0``) and no ``-fdebug-prefix-map``, ``-ffile-prefix-map``
  or ``-fdebug-compilation-dir``,
* a hash of the **preprocessed source**, which contains every included header
  and every macro expansion.

Consequences:

* Changes that leave the preprocessed source unchanged still hit, for
  example editing a comment without adding or removing lines.
* Moving the object file (``-o``) doesn't matter.
* The preprocessed source records header paths as the compiler found them.
  With absolute ``-I`` paths, checkouts in different directories get
  different keys. So do builds with ``-g``: their key includes the working
  directory, or the ``-ffile-prefix-map``/``-fdebug-prefix-map`` option,
  which usually contains it.
* Environment variables are not part of the key.

Interception never feeds the key. In exec mode a job's file accesses are
observed, but a hit must not depend on having seen every one of them, so the
key is computed from the command line and the preprocessed source only.
``corefarm run`` just routes compiles to ``corefarm``; whether a compile is
cached is decided the same way for the wrapper and for interception.

Options that are never cached
-----------------------------

Compiles with these options run normally and are not stored, because their
results can't be reproduced from the key (they write extra files next to the
object, or embed the output path or command line):

* ``--coverage``, ``-ftest-coverage``, ``-fprofile-arcs``, ``-fprofile-*``,
* ``-gsplit-dwarf``,
* ``-frecord-*`` (such as ``-frecord-gcc-switches``),
* ``-fdump-*``,
* ``-MJ`` (also joined, as ``-MJfile``),
* ``-fcrash-diagnostics*``,
* ``-ftime-report``, ``-ftime-trace*``.

``corefarm cache``
------------------

.. code-block:: console

   $ corefarm cache stats
   directory: /home/me/.cache/corefarm/results
   enabled:   yes
   entries:   1834
   size:      412.7 MiB of 5120 MiB
   hits:      5210 local, 1834 shared
   misses:    402
   shared:    https://cache.example.com:7710 (read-only)
   uploads:   0
   errors:    0 (shared cache unreachable or refused)
   $ corefarm cache clear
   cleared /home/me/.cache/corefarm/results

``stats`` is the default. Both commands also work while the cache is
switched off, on the directory it would use. The counters (hits, misses,
uploads, errors) count since the last ``clear``; ``shared`` hits are entries
downloaded from the shared cache.

.. _shared-cache:

Shared cache server
-------------------

``corefarm cache serve`` runs a cache server that many machines share. It
stores the same entries under the same keys as the local cache; the keys are
still computed by each client from the compiler, the options and the
preprocessed source, so the server never needs a compiler or the sources.

With a shared cache configured, each cacheable compile goes through:

1. the **local cache**: a hit is answered right away,
2. the **shared cache**: a hit is written to the local cache too, so the
   next build doesn't need the network,
3. the **compile** (locally or on a helper). When it succeeds, the result is
   stored locally and uploaded to the shared cache, unless the client is
   read-only.

The shared cache can never break or slow down a build much: every problem
(server down, wrong token, timeout, garbage reply) counts as a miss. The
client gives up connecting after 2 seconds and waits at most 10 seconds for
a reply. After a connection problem, it leaves the server alone for 30
seconds, so an unreachable server costs one timeout, not one per compile.

Running the server
~~~~~~~~~~~~~~~~~~

.. code-block:: console

   $ openssl rand -hex 32 > /etc/corefarm/cache-read.tokens
   $ openssl rand -hex 32 > /etc/corefarm/cache-write.tokens
   $ corefarm cache serve --listen 0.0.0.0:7710 --dir /var/lib/corefarm/cache \
         --max-size 51200 \
         --read-token-file /etc/corefarm/cache-read.tokens \
         --write-token-file /etc/corefarm/cache-write.tokens \
         --tls /etc/corefarm/tls
   [corefarm cache] listening on 0.0.0.0:7710 (dir: /var/lib/corefarm/cache, max: 51200 MiB, tls: yes, reads: token, writes: token)

See :ref:`corefarm cache serve <cache-serve>` for all options and
:doc:`configuration/services` for a systemd unit. The server evicts least
recently used entries like the local cache, so give it a generous
``--max-size``: a few times the size of one full build per compiler and
configuration you want to keep.

Tokens: CI writes, developers read
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The server knows two kinds of bearer token:

* **write tokens** (``--write-token-file``) may upload and download. Without
  this option nobody can upload.
* **read tokens** (``--read-token-file``) may only download. Without this
  option anybody who can reach the server may download.

Token files hold one token per line (``#`` starts a comment), so a token can
be replaced without downtime: add the new one, update the clients, remove
the old one, restart the server.

The usual setup gives write tokens to CI only and read tokens to developers:

* CI builds every commit of the main branches from a clean checkout. Its
  results are trustworthy and exactly what developers will build next.
* Developers' machines download, but never upload. A developer's
  experiments, local patches and half-finished changes don't fill the cache,
  and a compromised workstation can't plant object files that end up in
  everybody's builds.

Anyone with a write token can put arbitrary object files into other
people's builds, so treat write tokens like deployment credentials.

A developer's configuration file:

.. code-block:: toml

   [cache]
   remote = "https://cache.example.com:7710"
   remote_token = "<read token>"
   remote_read_only = true

and a CI job's environment:

.. code-block:: console

   $ export COREFARM_CACHE_REMOTE=https://cache.example.com:7710
   $ export COREFARM_CACHE_TOKEN="$CACHE_WRITE_TOKEN"     # from the CI secret store
   $ export COREFARM_CACHE_REMOTE_CA=/etc/corefarm/tls/ca.pem
   $ corefarm run -- make -j64

``remote_read_only`` makes the client skip uploads altogether. Without it, a
client with a read token still tries to upload, and the server refuses with
``403`` (counted as errors in ``corefarm cache stats``).

TLS
~~~

Without ``--tls``, the server speaks plain HTTP and tokens travel in clear
text: only use that on a trusted network. With ``--tls DIR``, the server
uses ``DIR/helper.pem`` and ``DIR/helper.key`` from ``corefarmd gen-certs``
(see :doc:`security`). Clients connect to ``https://`` URLs and verify the
server against the farm CA: :envvar:`COREFARM_CACHE_REMOTE_CA` or
``[cache] remote_ca``, by default ``ca.pem`` in the ``[daemon] tls``
directory. As everywhere in corefarm, the certificate name checked is
``corefarm-helper``, not the host name, so any address works. Clients need
no certificate of their own; the token identifies them.

Client settings
~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 30 22 48

   * - Variable
     - ``[cache]`` key
     - Meaning
   * - :envvar:`COREFARM_CACHE_REMOTE`
     - ``remote``
     - ``http://host:port`` or ``https://host:port``, optionally with a path
       prefix (``https://proxy/corefarm``) for a server behind a reverse
       proxy. Default: none.
   * - :envvar:`COREFARM_CACHE_TOKEN`
     - ``remote_token``
     - Bearer token sent to the server.
   * - :envvar:`COREFARM_CACHE_REMOTE_READ_ONLY`
     - ``remote_read_only``
     - Never upload. Default: off.
   * - :envvar:`COREFARM_CACHE_REMOTE_CA`
     - ``remote_ca``
     - CA certificate for ``https``. Default: ``ca.pem`` in the
       ``[daemon] tls`` directory.

Hits across machines
~~~~~~~~~~~~~~~~~~~~

A shared hit needs the same key as the compile that filled the cache:

* the **same compiler binary** and ``--version`` output: use the same
  toolchain packages or containers on CI and developer machines,
* the **same paths in the preprocessed source**: headers found through
  absolute ``-I`` paths carry the checkout location. Build with relative
  include paths, or check out at the same path everywhere,
* for debug builds, the **same working directory**, or
  ``-ffile-prefix-map=$PWD=.`` (the key then contains the option instead of
  the directory, and it has to match too, so prefer a fixed checkout path or
  relative build directories),
* the **same options**, of course.

``COREFARM_VERBOSE=1`` prints ``shared cache hit`` for every hit from the
server and the reason for every shared-cache error.

Sharing a cache directory
~~~~~~~~~~~~~~~~~~~~~~~~~

Entries are written atomically (to a temporary file, then renamed), so
several builds can use the same local directory at the same time, and a
directory on NFS technically works. Prefer the cache server, though: with a
shared directory everybody who can write it can plant object files, hits
across machines need the same compiler and paths just the same, and eviction
runs in every client, all of which must use the same size limit.

Don't combine it with ccache in front of corefarm (see
:doc:`examples/build-systems`): use one cache or the other.

Troubleshooting
---------------

``COREFARM_VERBOSE=1`` prints ``corefarm: cache hit for src/main.c`` for
every hit, and the reason when the cache can't be used (for example, the
compiler can't be run with ``--version``). Corrupt or truncated entries are
deleted and treated as misses; entries from the shared cache are checked
before they are used or stored locally.

If shared hits never happen, compare the ``errors`` counter of
``corefarm cache stats`` (connection or token problems) with the server's
log, which has one line per request with its status code (``401``: missing
or wrong token, ``403``: read token used for an upload, ``404``: not in the
cache).
