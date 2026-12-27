Result cache
============

The result cache keeps the object file of every successful compile. When the
same compile comes up again (after ``make clean``, on another branch, in a
second checkout), corefarm writes the stored object file instead of
compiling, on your machine and in a fraction of the time.

The cache is off by default. It works with or without ``corefarmd`` and
helpers: the lookup happens in ``corefarm`` before a job is scheduled, so a
hit never takes a slot.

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
it.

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
   $ corefarm cache clear
   cleared /home/me/.cache/corefarm/results

``stats`` is the default. Both commands also work while the cache is
switched off, on the directory it would use.

Sharing a cache
---------------

The cache is meant for one user on one machine. Entries are written
atomically (to a temporary file, then renamed), so several builds can use
the same directory at the same time, and a shared directory (for example on
NFS) technically works, with caveats:

* **Trust.** Anyone who can write the directory can plant object files that
  end up in your builds. Only share it between users who trust each other.
* **Hits across machines** need the identical compiler binary and identical
  paths in the preprocessed source.
* **Eviction** runs in every client; all of them must use the same size limit.

Don't combine it with ccache in front of corefarm (see
:doc:`examples/build-systems`): use one cache or the other.

Troubleshooting
---------------

``COREFARM_VERBOSE=1`` prints ``corefarm: cache hit for src/main.c`` for
every hit, and the reason when the cache can't be used (for example, the
compiler can't be run with ``--version``). Corrupt or truncated entries are
deleted and treated as misses.
