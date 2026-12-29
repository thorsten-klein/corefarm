.. meta::
   :description: corefarm compared with distcc, icecream (icecc), sccache and
      Incredibuild: helpers, toolchains, Windows, caching, security, and when another tool fits better.

corefarm, distcc, icecream, sccache and Incredibuild
====================================================

All five tools run compile jobs on other machines. They differ in what the helpers
need, how jobs are shared out, and what else they can do.

.. list-table::
   :header-rows: 1
   :widths: 14 19 16 16 17 18
   :class: wrap

   * -
     - corefarm
     - distcc
     - icecream
     - sccache
     - Incredibuild
   * - Main purpose
     - Distributed builds, with a cache
     - Distributed builds
     - Distributed builds
     - Compiler cache, can also distribute
     - Distributed builds and other tools, with a cache
   * - Who picks the helper
     - Your machine. Your own cores fill up first. A coordinator is optional.
     - Your machine, from a list of hosts
     - A central scheduler, which prefers fast and free machines
     - A central scheduler
     - A coordinator, which gives out idle cores
   * - Compiler on the helpers
     - Not needed on Linux: helpers fetch the files they need. Needed in compile mode.
     - Needed, best in the same version
     - Not needed: your machine sends an archive with the compiler
     - Not needed: your machine sends an archive with the compiler
     - Not needed: helpers fetch the files they need
   * - How to use it in a build
     - ``corefarm run`` catches all compiler calls on Linux. Or ``CC="corefarm gcc"``.
     - ``CC=distcc``, or links in ``PATH``
     - Links in ``PATH``
     - As a compiler wrapper
     - Visual Studio plug-in, or a command before the build (``ib_console`` on Linux)
   * - If a helper fails
     - The job runs locally
     - The job runs locally
     - The job runs locally
     - The job runs locally
     - The job is given out again
   * - Windows
     - Build machines and helpers
     - Not covered by its docs
     - Build machines with Cygwin
     - Build machines; helpers need Linux or FreeBSD
     - Build machines and helpers
   * - Languages
     - C and C++. On Linux also other tools, such as code generators.
     - C, C++, Objective-C
     - C, C++
     - C, C++, Rust, CUDA and more
     - C, C++, Rust and more. Also game engines and other tools.
   * - Result cache
     - Local, and a shared server
     - No, works with ccache
     - No, works with ccache
     - Local, and many cloud storages
     - Local and shared, in the Business and Enterprise plans
   * - Security
     - Mutual TLS, sandbox on Linux helpers
     - SSH, or login with GSSAPI
     - For trusted networks only
     - Login with tokens, HTTPS, sandbox on helpers
     - TLS, but traffic between machines is not encrypted by default
   * - Web UI
     - Yes, with the coordinator
     - No
     - No, but monitor programs exist
     - No
     - Yes
   * - License
     - Not chosen yet, the source is public
     - Open source (GPL)
     - Open source (GPL)
     - Open source (Apache)
     - Commercial, with a free plan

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

**Incredibuild** fits if you want a product with support, use Visual Studio or a game
engine, or want ready-made cloud helpers.

corefarm is still a preview. The other four have been in use for much longer. See the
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
* **Incredibuild on Linux:** replace ``ib_console make -j 40`` with
  ``/opt/corefarm/corefarm run -- make -j 40``.

:doc:`getting-started` shows the first build.

.. note::

   This page is from December 2026 and uses the public documentation of
   `distcc <https://github.com/distcc/distcc>`__,
   `icecream <https://github.com/icecc/icecream>`__,
   `sccache <https://github.com/mozilla/sccache>`__ and
   `Incredibuild <https://docs.incredibuild.com/>`__. Is something wrong or old? Please
   `open an issue <https://github.com/thorsten-klein/corefarm/issues>`__.
