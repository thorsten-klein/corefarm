.. meta::
   :description: The result cache of corefarm: ccache-style keys, a local cache and a
      shared cache server for CI and the team.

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

   $ COREFARM_CACHE=1 /opt/corefarm/corefarm run -- make -j64
   $ COREFARM_CACHE=1 make -j64 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"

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

   $ /opt/corefarm/corefarm cache stats
   directory: /home/me/.cache/corefarm/results
   enabled:   yes
   entries:   1834
   size:      412.7 MiB of 5120 MiB
   hits:      5210 local, 1834 shared
   misses:    402
   shared:    https://cache.example.com:7710 (read-only)
   uploads:   0
   errors:    0 (shared cache unreachable or refused)
   $ /opt/corefarm/corefarm cache clear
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
   $ /opt/corefarm/corefarm cache serve --listen 0.0.0.0:7710 --dir /var/lib/corefarm/cache \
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
   $ /opt/corefarm/corefarm run -- make -j64

``remote_read_only`` makes the client skip uploads altogether. Without it, a
client with a read token still tries to upload, and the server refuses with
``403`` (counted as errors in ``corefarm cache stats``).

TLS
~~~

Without ``--tls``, the server speaks plain HTTP and tokens travel in clear
text: only use that on a trusted network. With ``--tls DIR``, the server
uses ``DIR/helper.pem`` and ``DIR/helper.key`` from ``corefarm certs``
(see :doc:`security`). Clients connect to ``https://`` URLs and verify the
server against the farm CA: :envvar:`COREFARM_CACHE_REMOTE_CA` or
``[cache] remote_ca``, by default ``ca.pem`` in the ``[daemon] tls``
directory. As everywhere in corefarm, the certificate name checked is
``corefarm-helper``, not the host name, so any address works. For ``curl``
or a browser, issue the server a certificate with its real name:
``corefarm certs issue --role helper --name cache --san cache.example.com``.

Client certificates instead of tokens
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Over HTTPS, clients whose ``[daemon] tls`` directory holds ``initiator.pem``
and ``initiator.key`` present that certificate to the cache server. A valid
certificate from the farm CA then counts like a token, as set by
:option:`corefarm cache serve --cert-access`: ``read`` (default), ``write`` or
``none``. So developers with a :ref:`personal certificate <issue-certs>`
need no read token at all, and the server log names them:

.. code-block:: text

   [corefarm cache] 10.0.0.23:51522 alice (initiator) GET /v1/3f9c0a1b2c3d4e5f... 200 18342

Revoked certificates (``revoked.txt`` in the TLS directory, or
:option:`corefarm cache serve --revoked`) fail the handshake. Clients without
a certificate still connect and use their tokens.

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
  absolute ``-I`` paths carry the checkout location, and so do the headers
  of an SDK installed under each user's home directory. Configure
  :ref:`base directories <base-dir>`,
* for debug builds, the **same working directory**, relative to the base
  directory when one is configured,
* the **same options**, of course.

.. _base-dir:

Base directories: hits across checkout paths
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Build systems such as CMake pass absolute paths (``-I/home/alice/ws/include``,
``/home/alice/ws/src/a.c``), and the preprocessed source keeps them in its
line markers. With ``-g`` they also end up in the debug info. So Alice in
``/home/alice/ws``, Bob in ``/home/bob/src/ws`` and CI in
``/builds/1234/ws`` all get different keys for the same sources, and the
shared cache rarely hits. Tell corefarm which directories don't matter, like
ccache's ``base_dir``:

.. code-block:: toml

   [cache]
   base_dir = ["~/ws", "~/sdk-1.0"]     # checkouts and toolchain/SDK installs

or :envvar:`COREFARM_CACHE_BASEDIR` (``:``-separated; ``;`` on Windows),
for example in CI: ``COREFARM_CACHE_BASEDIR=$CI_PROJECT_DIR``. ``~`` stands
for the home directory; relative paths and ``/`` are ignored.

For every cacheable compile, corefarm then

* adds ``-ffile-prefix-map=<base>=.`` for each base directory, so the object
  file says ``./src/a.c`` instead of ``/home/alice/ws/src/a.c`` in its debug
  info and in ``__FILE__``, wherever it was built, and
* computes the key with each base prefix replaced by ``.`` in the compile
  options, in the line markers of the preprocessed source and in the working
  directory that debug info records, which is exactly what the prefix map
  does to the object.

Same key, same object: a hit is byte for byte what the compile would have
produced. Things to know:

* **Debug info contains relative paths.** File names are relative to the
  base directory (``./src/a.c``), and so is the compilation directory
  (``./build``). Point the debugger at your checkout, e.g. ``gdb -ex
  'directory /home/alice/ws'`` or ``set substitute-path . /home/alice/ws``,
  and IDEs at the source root. ``__FILE__`` and ``assert()`` messages print
  relative paths too.
* The **build directory** inside the base directory still counts for debug
  builds (``./build`` and ``./build-debug`` are different compilation
  directories), so use the same build directory name everywhere.
* Dependency files (``-MD``) and the build itself keep absolute paths; only
  the cache key and the object's embedded paths change.
* Warnings replayed from a hit mention the paths of the machine that
  compiled it.
* The compiler must support ``-ffile-prefix-map`` (GCC 8, Clang 10 or
  newer). corefarm checks once per compiler; older ones compile without base
  directories. MSVC compiles don't use base directories.
* All base directories are mapped to ``.``. Overlapping ones are fine: the
  longest matching prefix wins, in the key and in the compiler.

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
