Known limitations
=================

* ``corefarm run`` only catches compiler calls on Linux. On macOS and Windows, use the
  :doc:`compiler wrapper <examples/build-systems>`.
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
* No macOS release archives or CI jobs for now; build from source.
* Helper schedules use UTC on Windows.
