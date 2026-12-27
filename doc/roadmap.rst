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
     - Configuration file; coordinator with a web UI: helper discovery, build
       monitor and history, donated cores adjustable at runtime, schedules,
       limits per build, load-aware helper selection; result cache with
       ccache-style keys (compiler identity, command line, preprocessed
       source). Interception only routes jobs; it never decides what is cached.
     - planned

Known limitations
-----------------

* Exec mode is Linux to Linux on the same CPU architecture. Other combinations
  use compile mode.
* Files are transferred whole. The first job on a fresh helper also pays for
  large files such as ``locale-archive``; later jobs read them from the cache.
* The sandbox doesn't isolate the network yet.
* In compile mode, helpers need the same compiler version as the initiator,
  and preprocessing uses initiator CPU.
* Helpers come from a static list per initiator, and initiators don't
  coordinate their use of shared helpers.
