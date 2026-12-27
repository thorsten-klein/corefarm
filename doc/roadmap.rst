Roadmap
=======

.. list-table::
   :header-rows: 1
   :widths: 10 75 15

   * - Milestone
     - Scope
     - Status
   * - M0
     - Preprocess locally, compile remotely, local-first scheduling, per-job
       fallback, cross-platform
     - done
   * - M1
     - Exec mode: helpers see the initiator's file tree through a FUSE view and
       an overlayfs sandbox. No toolchain needed on helpers.
     - done
   * - M2
     - Content-addressed cache on helpers, metadata cache, mutual TLS,
       compression
     - done
   * - M3
     - Process interception (``LD_PRELOAD``): any build system, no ``CC=``
       needed, non-compiler tools
     - done
   * - M4
     - :doc:`Configuration file <configuration/config-file>`;
       :doc:`coordinator <configuration/corefarm-coordinator>` with a web UI:
       helper discovery, build monitor and history, donated cores adjustable
       at runtime, schedules, limits per initiator, load-aware helper
       selection; :doc:`result cache <cache>` with ccache-style keys
       (compiler identity, command line, preprocessed source). Interception
       only routes jobs; it never decides what is cached.
     - done

Known limitations
-----------------

* Exec mode is Linux to Linux on the same CPU architecture. Other combinations
  use compile mode.
* Files are transferred whole. The first job on a fresh helper also pays for
  large files such as ``locale-archive``; later jobs read them from the cache.
* The sandbox doesn't isolate the network yet.
* In compile mode, helpers need the same compiler version as the initiator,
  and preprocessing uses initiator CPU.
* Without a coordinator, helpers come from a static list per initiator, and
  initiators don't coordinate their use of shared helpers. With one, the
  limit per initiator is a fixed cap, not a fair share between concurrent
  builds.
* The coordinator's web UI has no login of its own; it relies on listening
  on loopback (or an authenticating reverse proxy). Build history is kept in
  memory only.
* The result cache is local to one machine; there is no shared or remote
  cache.
* Helper schedules use UTC on Windows.
