Development
===========

Building
--------

.. code-block:: console

   $ cargo build                 # debug
   $ cargo build --release       # optimized, stripped

Rust 1.85 or newer. On Linux a C compiler is needed for the interception
library (``crates/corefarm/shim``); without one, ``corefarm run`` is disabled.
The library is linked without libc, so it loads into build tools of any glibc
or musl.

Tests
-----

.. code-block:: console

   $ cargo test                                       # unit tests
   $ cargo clippy --all-targets -- -D warnings
   $ cargo fmt --all --check
   $ pip install --only-binary :all: --require-hashes -r tests/integration/requirements.txt
   $ python -m pytest tests/integration               # integration tests (Linux, macOS)
   $ python tests/smoke.py --bin target/release        # minimal smoke test (any OS)

The integration tests start real helpers and daemons on this machine and
build ``tests/e2e/sample`` through them. They cover compile and exec mode,
interception, export and output policies, secret filtering, mutual TLS,
caching, fallbacks and scheduling.

* ``COREFARM_BIN=target/release`` skips the ``cargo build`` step.
* Sandbox tests are skipped where user namespaces or FUSE are missing, unless
  ``COREFARM_REQUIRE_SANDBOX=1`` is set (CI sets it on Linux).

Documentation
-------------

.. code-block:: console

   $ pip install -r doc/requirements.txt
   $ sphinx-build -W -b html doc doc/_build/html

The *Docs* workflow builds the documentation for every pull request and
publishes it to the ``gh-pages`` branch (GitHub Pages) on every push to
``develop``.

Layout
------

.. code-block:: text

   crates/
     proto/             wire protocol, TLS, transport, config file (config.rs), shared helpers
     corefarm/          wrapper (args.rs: what can be distributed), result cache (cache.rs),
                        `run`, LD_PRELOAD shim
     corefarmd/         initiator daemon: scheduler (sched.rs), export policy (exports.rs)
     corefarm-helper/   helper: content cache (cas.rs), sandbox (sandbox.rs),
                        FUSE view (vfs.rs), sandbox <-> daemon relay (proxy.rs),
                        runtime control and schedules (control.rs)
     coordinator/       corefarm-coordinator: farm state (state.rs), web UI and JSON API
                        (http.rs, ui.html)
   tests/
     integration/       pytest suite
     smoke.py           portable smoke test
     e2e/sample/        sample C/C++ project used by the tests
   doc/                 this documentation
   .github/workflows/   CI, release builds, docs

Protocol
--------

All messages are length-prefixed (``u32`` big-endian) bincode frames with
fixed-width little-endian integers, defined in ``crates/proto``. A golden-bytes
unit test pins the encoding, and CI runs it on every OS, so all platforms
interoperate. ``PROTOCOL_VERSION`` is bumped on every incompatible change;
helpers reject other versions.

Connections:

* ``corefarm`` ↔ ``corefarmd``: Unix socket (Windows: loopback TCP).
  ``Acquire`` → ``RunLocal`` / ``RunRemote(mode)`` / ``Fallback``, then the
  job and its result.
* ``corefarmd`` ↔ ``corefarm-helper``: TCP, optionally mutual TLS. ``Hello``
  probes; ``Compile`` and ``Exec`` jobs. During an exec job the helper sends
  file requests (``Stat``, ``ReadDir``, ``Read``) and ``corefarmd`` answers
  them, until the helper sends ``Done``.
* ``corefarm`` → ``corefarmd``: ``CacheHit`` reports a result cache hit.
* ``corefarm-helper`` ↔ ``corefarm-coordinator``: TCP, optionally mutual TLS.
  ``HelperHello``, then ``HelperStatus`` every 2 seconds, answered with
  ``HelperSettings`` (enabled, slots).
* ``corefarmd`` ↔ ``corefarm-coordinator``: TCP, optionally mutual TLS.
  ``DaemonHello``, then ``DaemonPoll`` (carrying finished jobs) every 2
  seconds, answered with ``Helpers`` (usable helpers and the per-initiator
  limit).
* Inside the helper, each exec job runs in a child process
  (``corefarm-helper sandbox <dir>``) that talks to its parent over a pipe.

Exec mode internals
-------------------

1. The sandbox child creates a user and mount namespace, mapping the helper's
   own user.
2. It mounts a FUSE file system (served by the child itself) that shows the
   initiator's tree: metadata from ``Stat``/``ReadDir``, contents from the
   content cache by BLAKE3 hash.
3. It mounts overlayfs: FUSE as the lower layer, a tmpfs as the upper layer,
   plus binds for ``/dev``, ``/proc``, ``/sys`` and a private ``/tmp``.
4. It runs the command chrooted into the overlay, with ``no_new_privs``.
5. Afterwards it turns the upper layer into a list of changed, created and
   deleted files (overlayfs whiteouts become deletions) and sends it to the
   initiator.

Design boundary: caching and interception
-----------------------------------------

To stay clear of software patents covering build caching via system-call
interception (specifically Incredibuild's US 11,687,362 B2 / EP 4327213 A1),
keep a strict separation between interception/sandboxing and the result cache:

* **Process interception** (``crates/corefarm/shim/corefarm_shim.c``) hooks
  only process creation (``exec*`` / ``posix_spawn*``) to route jobs to
  ``corefarm``. Do not hook file I/O syscalls to record inputs or outputs for
  caching.
* **Result caching** (``crates/corefarm/src/cache.rs``) must derive cache keys
  and output paths only from explicit pre-execution data (command line,
  compiler identity, preprocessed source, or—if task caching is ever added in
  ``tasks.rs``—explicitly declared inputs and outputs).
* **Exec-mode FUSE and overlayfs** (``vfs.rs``, ``sandbox.rs``, ``cas.rs``)
  are strictly for lazy remote file access, export-policy enforcement, and
  returning a job's writes to the initiator. Do not feed FUSE-observed reads
  into cache keys or store overlayfs-discovered outputs for reuse across
  subsequent tasks.

Releases
--------

The version comes from the git tags, not from ``Cargo.toml``. To make a release:

1. On GitHub, open *Releases*, *Draft a new release*.
2. Enter a new tag, for example ``v0.2.0``, and choose ``develop``. The tag must start
   with ``v``.
3. Write the notes, or let GitHub generate them. Click *Publish release*.

The *Build* workflow then builds this version and adds the files to the release: the
archive for all systems (``packaging/bundle.sh``), the archives for each system, the
documentation PDF and ``SHA256SUMS``. It does not change the notes. This takes some
minutes.

A pushed tag alone makes no release. It only changes the version of later builds.

Other builds get a version from the last tag before them. ``packaging/version.sh``
prints it:

.. list-table::
   :header-rows: 1

   * - Commit
     - Version
   * - on the tag ``v0.2.0``
     - ``0.2.0``
   * - after ``v0.2.0``
     - ``0.2.1-dev.57.gabc1234``
   * - after ``v0.3.0-rc.1``
     - ``0.3.0-rc.1.dev.57.gabc1234``
   * - without git, for example from a source archive
     - ``0.0.0``

``57`` is the number of the run on GitHub Actions. In local builds it is the number of
commits since the tag. The version after a release is higher than the release, so
helpers install these builds, too.

To build the assets again for an existing tag (for example after a failed
run), start the *Build* workflow manually and enter the tag; the files of the
release are replaced.

The PDF is built with ``sphinx-build -M latexpdf doc doc/_build`` and needs
XeLaTeX and the DejaVu fonts (``texlive-xetex``, ``texlive-latex-extra``,
``fonts-dejavu`` on Debian and Ubuntu).
