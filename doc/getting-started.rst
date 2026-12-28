Getting started
===============

This guide takes you from nothing to a distributed build in a few minutes,
along one path: **install, start helpers, corefarm init, corefarm doctor,
build**. You need:

* an **initiator**: the machine where you run your build,
* one or more **helpers**: machines that donate CPU cores,
* a C or C++ project that builds with gcc or clang.

To try corefarm on a single machine first, see
:doc:`examples/single-machine`.

1. Install
----------

On every machine (initiator and helpers):

.. code-block:: console

   $ curl -fsSL https://github.com/thorsten-klein/corefarm/releases/latest/download/install.sh | sh
   $ corefarm --version
   corefarm 0.1.0

The script downloads the archive for your machine, checks it and puts the four
binaries on your ``PATH``. Packages, Windows and building from source are
covered in :doc:`installation`.

2. Start a helper
-----------------

On each machine that should donate cores, as a **normal user** (not root):

.. code-block:: console

   $ corefarm-helper --listen 0.0.0.0:7700 --slots 16
   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, network: isolated, tls: no)

``--slots`` is the number of jobs this machine accepts at once: usually its
number of cores, or fewer if someone works on it. ``sandbox: yes`` means the
helper can run your build's own compiler (exec mode) and needs nothing else
installed; with ``no``, a preceding ``exec jobs disabled: ...`` line tells you
why (see :ref:`sandbox-requirements`), and the helper needs the same compiler
as the initiator (compile mode). To keep it running, see
:doc:`configuration/services`.

.. warning::

   Without TLS anyone who can reach port 7700 can submit jobs. That is fine
   for a first test on a trusted network. Set up TLS before real use, see
   :doc:`security`.

3. Tell corefarm where the helpers are
--------------------------------------

On your machine:

.. code-block:: console

   $ corefarm init --helper buildbox1:7700=16 --helper buildbox2:7700=16
   wrote /home/me/.config/corefarm/config.toml
   corefarmd is started on demand by builds.

   Checking the setup (corefarm doctor):
   ...

``corefarm init`` writes ``~/.config/corefarm/config.toml``. Run without
options in a terminal, it asks for the helpers (or a coordinator), directories
outside your project that builds read, and whether to turn on the result
cache. If your farm has a coordinator, use ``--coordinator HOST:7690``
instead of ``--helper``; if your admin gave you a bundle with certificates,
``--join BUNDLE`` sets up TLS as well (see :ref:`init-join`). All options are
in :doc:`configuration/doctor`.

You don't need to start ``corefarmd`` yourself: the first build that needs it
starts it in the background, logging to
``~/.local/state/corefarm/corefarmd.log``. To start it with your login
session instead, add ``--service`` (systemd user unit).

4. Check the setup
------------------

.. code-block:: console

   $ corefarm doctor

   Configuration
     ✓ config file /home/me/.config/corefarm/config.toml

   corefarmd
     · corefarmd was not running; started it in the background
     ✓ running: pid 4711, version 0.1.0, at /run/user/1000/corefarm.sock

   Helpers
     ✓ helper buildbox1:7700: linux/x86_64, 16 slots, sandbox yes
     ✗ helper buildbox2:7700: linux/x86_64, 16 slots, sandbox yes: unreachable: Connection refused
         fix:
           check that corefarm-helper runs on buildbox2:7700 and listens on a reachable address
     ✓ sandboxed exec mode available: whole compiler runs and allowed tools go remote
     · 8 local slots, 16 helper slots
         jobs fill the local slots first; only jobs beyond them go to helpers
         fix:
           build with at least -j24 (e.g. corefarm run -- make -j24)
   ...
   1 problems keep jobs from going to helpers (1 warnings); fixes are above.

Every ``✗`` comes with the fix. Then ask where the jobs of *your* build would go:

.. code-block:: console

   $ cd my-project
   $ corefarm doctor -- make -j24

   Command
     · traced `make -j24`: stopped the build after 3 intercepted commands
     ✓ gcc src/main.c: recognized, would run on a helper in exec mode
     ✗ 2 files it reads are not exported: the remote result would be discarded
         project root (exported): /home/me/my-project
         /home/me/sdk/include/board.h
         /home/me/sdk/include/regs.h
         fix:
           add to /home/me/.config/corefarm/config.toml, then restart corefarmd:
             [daemon]
             exports = ["/home/me/sdk"]

In this trace mode the build's compilers run locally and are only recorded;
the build is stopped after a few compile jobs. Exit code 1 means something
keeps jobs local.

5. Build
--------

.. code-block:: console

   $ corefarm run -- make -j24
   ...
   [corefarm] build finished in 41.2 s: 412 jobs (380 remote, 32 local, 0 cached, 0 fallback), cache hits 0 %

``corefarm run`` (Linux) intercepts every compiler call made by the build, so
neither the build files nor ``CC`` need to change. That includes cross
compilers called by absolute path, such as an ``arm-none-eabi-gcc`` from an
SDK unpacked in your home directory: their installation is exported to the
helpers automatically. With helpers available, ``corefarm run`` also sets
``MAKEFLAGS`` and ``CMAKE_BUILD_PARALLEL_LEVEL`` to all slots combined
unless you set them, so ``make`` and ``cmake --build`` work without ``-j``;
``ninja`` still needs ``-j 40``. On macOS and Windows, or if
you prefer to be explicit, use the wrapper:

.. code-block:: console

   $ make -j24 CC="corefarm gcc" CXX="corefarm g++"

Reading the build summary
~~~~~~~~~~~~~~~~~~~~~~~~~

* **remote**: ran on a helper.
* **local**: ran on one of your local slots. Local slots fill first, so with
  ``-j`` no larger than the local slots everything stays local. Raise ``-j``
  to local plus helper slots.
* **cached**: answered from the :doc:`result cache <cache>`.
* **fallback**: corefarm tried, gave up and ran the job locally. The next
  line lists the most frequent reasons:

  .. code-block:: text

     [corefarm] top fallback reasons: 92x corefarmd not reachable at /run/user/1000/corefarm.sock: ...; 2x job used /home/me/sdk/x.h, which is not exported

  ``corefarmd not reachable``: run ``corefarm doctor``. ``not exported``:
  add the directory to ``[daemon] exports`` (``corefarm doctor -- <build>``
  prints the line). ``rejected job``: the helper refused it, often because
  it lacks the compiler for compile mode.

* ``0 jobs``: no compiler was intercepted. The build was up to date, uses a
  compiler name corefarm doesn't know (``corefarm run --intercept NAME``), or
  runs the compiler in a way ``LD_PRELOAD`` can't see. ``corefarm doctor --
  <build>`` says which.

``corefarmd`` logs one line per job (``local``, ``remote``, ``fallback`` with
the reason) in ``~/.local/state/corefarm/corefarmd.log``, or in its terminal
when you started it yourself. Set ``COREFARM_VERBOSE=1`` to have the wrapper
print fallback reasons in your build output, too.

Optional: a coordinator
-----------------------

With more than a few helpers or several developers, run one coordinator. It
finds the helpers, shares them fairly and shows every build, labeled with its
project, directory and command, in a web UI:

.. code-block:: console

   coord$ corefarm-coordinator
   buildbox1$ corefarm-helper --listen 0.0.0.0:7700 --coordinator coord:7690
   me$ corefarm init --coordinator coord:7690 --force

See :doc:`configuration/corefarm-coordinator` and :doc:`examples/team-farm`.

Next steps
----------

* Secure the farm with mutual TLS: :doc:`security`.
* Run helpers as services: :doc:`configuration/services`.
* Reuse results of identical compiles: :doc:`cache`.
* Keep settings in a file: :doc:`configuration/config-file`.
* Recipes for CMake, Ninja, autotools and more: :doc:`examples/build-systems`.
* Understand what happens under the hood: :doc:`concepts`.
