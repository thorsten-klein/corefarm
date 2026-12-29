.. meta::
   :description: corefarm compared with distcc, icecream (icecc) and sccache: helpers,
      toolchains, Windows, caching, security, and when another tool fits better.

corefarm, distcc, icecream and sccache
======================================

All four tools run compile jobs on other machines. They differ in what the helpers
need, how jobs are shared out, and what else they can do.

.. list-table::
   :header-rows: 1
   :widths: 16 24 20 20 20
   :class: wrap

   * -
     - corefarm
     - distcc
     - icecream
     - sccache
   * - Main purpose
     - Distributed builds, with a cache
     - Distributed builds
     - Distributed builds
     - Compiler cache, can also distribute
   * - Who picks the helper
     - Your machine. Your own cores fill up first. A coordinator is optional.
     - Your machine, from a list of hosts
     - A central scheduler, which prefers fast and free machines
     - A central scheduler
   * - Compiler on the helpers
     - Not needed on Linux: helpers fetch the files they need. Needed in compile mode.
     - Needed, best in the same version
     - Not needed: your machine sends an archive with the compiler
     - Not needed: your machine sends an archive with the compiler
   * - How to use it in a build
     - ``corefarm run`` catches all compiler calls on Linux. Or ``CC="corefarm gcc"``.
     - ``CC=distcc``, or links in ``PATH``
     - Links in ``PATH``
     - As a compiler wrapper
   * - If a helper fails
     - The job runs locally
     - The job runs locally
     - The job runs locally
     - The job runs locally
   * - Windows
     - Build machines and helpers
     - Not covered by its docs
     - Build machines with Cygwin
     - Build machines; helpers need Linux or FreeBSD
   * - Languages
     - C and C++. On Linux also other tools, such as code generators.
     - C, C++, Objective-C
     - C, C++
     - C, C++, Rust, CUDA and more
   * - Result cache
     - Local, and a shared server
     - No, works with ccache
     - No, works with ccache
     - Local, and many cloud storages
   * - Security
     - Mutual TLS, sandbox on Linux helpers
     - SSH, or login with GSSAPI
     - For trusted networks only
     - Login with tokens, HTTPS, sandbox on helpers
   * - Web UI
     - Yes, with the coordinator
     - No
     - No, but monitor programs exist
     - No

Which one fits?
---------------

**corefarm** fits if you want to use the idle cores of normal office machines, do not
want to install compilers on them, or have Linux and Windows machines in one farm.

**distcc** fits if all machines have the same compiler already and you want a small
tool that has been in use for many years.

**icecream** fits if you have a trusted network of Unix machines and want a proven
central scheduler.

**sccache** fits if you mostly need a cache, build Rust or CUDA, or want to keep the
cache in a cloud storage.

corefarm is still a preview. The other three have been in use for much longer. See the
:doc:`roadmap` for what is done and for known limits.

Coming from another tool
------------------------

* **distcc:** replace ``CC="distcc gcc"`` with ``CC="/opt/corefarm/corefarm gcc"``. Or
  leave ``CC`` as it is and start the build with ``/opt/corefarm/corefarm run --``. You
  need no list of hosts if you use a
  :doc:`coordinator <configuration/corefarm-coordinator>`.
* **icecream:** remove its directory from ``PATH``. The
  :doc:`coordinator <configuration/corefarm-coordinator>` does the work of the
  scheduler.
* **sccache or ccache:** corefarm has its own :doc:`result cache <cache>`. Remove the
  other wrapper from ``CC`` and ``CMAKE_CXX_COMPILER_LAUNCHER``.

:doc:`getting-started` shows the first build.

.. note::

   This page is from December 2026 and uses the public documentation of
   `distcc <https://github.com/distcc/distcc>`__,
   `icecream <https://github.com/icecc/icecream>`__ and
   `sccache <https://github.com/mozilla/sccache>`__. Is something wrong or old? Please
   `open an issue <https://github.com/thorsten-klein/corefarm/issues>`__.
