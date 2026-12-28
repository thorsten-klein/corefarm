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
   * - M5
     - Build monitor: live timeline per build (one lane per slot), persistent
       build and job history, utilization and time-saved statistics, CSV
       export; build summary at the end of ``corefarm run``
     - done
   * - M6
     - :ref:`Shared result cache <shared-cache>` (``corefarm cache serve``,
       read and write tokens); :doc:`task files <tasks>` for generic task
       distribution (shaders, assets, test shards); allow list of remote
       tools
     - done
   * - M7
     - :doc:`MSVC <examples/visual-studio>`: ``cl.exe`` and ``clang-cl``
       jobs (local preprocessing, ``/Zi`` to ``/Z7``, one job per source),
       helpers advertise toolchains, result cache for MSVC, MSBuild and
       CMake integration
     - done (not yet verified against a real Visual Studio installation)
   * - M8
     - Helper pools, initiator priorities and fair share; coordinator login
       with roles, API tokens and audit log; autoscale hooks for
       :doc:`cloud helpers <examples/cloud-bursting>`; coordinator
       failover; network isolation in the sandbox; block-wise transfer of
       large files; .deb/.rpm packages, install script, Windows services,
       ``corefarm-helper status|pause|resume``
     - done

Known limitations
-----------------

* Exec mode is Linux to Linux on the same CPU architecture. Other combinations
  use compile mode. There is no sandbox on Windows or macOS yet.
* In compile mode, helpers need the same compiler version as the initiator,
  and preprocessing uses initiator CPU.
* MSVC: precompiled headers are never used remotely (``COREFARM_MSVC_PCH=expand``
  compiles without them); C++ modules and ``/sourceDependencies`` run
  locally. The ``cl.exe`` path is tested on Linux with ``clang-cl`` and in
  Windows CI, not yet with Visual Studio itself.
* Coordinator failover has no state replication; login sessions are kept in
  memory, so a coordinator restart signs everyone out. The web UI speaks
  plain HTTP; use a reverse proxy for HTTPS.
* Autoscale commands have no timeout, and ``scale_down`` is offered every
  idle helper; the script decides which ones to remove.
* The shared cache server trusts holders of a write token; it doesn't verify
  entry contents.
* No tray icon and no MSI installer yet; helpers are controlled with
  ``corefarm-helper status|pause|resume``.
* The macOS programs are not signed, and CI only tests the setup there.
* Helper schedules use UTC on Windows.
