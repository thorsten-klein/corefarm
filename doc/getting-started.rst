Getting started
===============

This guide takes you from nothing to a distributed build in about five
minutes. You need:

* an **initiator**: the machine where you run your build,
* one or more **helpers**: machines that donate CPU cores,
* a C or C++ project that builds with gcc or clang.

To try corefarm on a single machine first, see
:doc:`examples/single-machine`.

1. Install
----------

Download the archive for your platform from the
`releases page <https://github.com/thorsten-klein/corefarm/releases>`_ and put
the binaries on your ``PATH`` on every machine:

.. code-block:: console

   $ tar xf corefarm-0.1.0-x86_64-unknown-linux-musl.tar.gz
   $ sudo install corefarm-0.1.0-x86_64-unknown-linux-musl/corefarm* /usr/local/bin/
   $ corefarm --version
   corefarm 0.1.0

The Linux binaries are static and run on any distribution. Other platforms
and building from source are covered in :doc:`installation`.

2. Start a helper
-----------------

On each machine that should donate cores, as a **normal user** (not root):

.. code-block:: console

   $ corefarm-helper --listen 0.0.0.0:7700 --slots 16
   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 16, sandbox: yes, network: isolated, tls: no)
   [corefarm-helper] WARNING: no --tls. Anyone who can reach 0.0.0.0:7700 can run jobs on this machine. ...

``--slots`` is the number of jobs this machine accepts at once: usually its
number of cores, or fewer if someone works on it.

``sandbox: yes`` means the helper can run your build's own compiler (exec
mode) and needs nothing else installed. If it says ``no``, a preceding
``exec jobs disabled: ...`` line tells you why; see :ref:`sandbox-requirements`. The helper still works, but
needs the same compiler as the initiator (compile mode).

.. warning::

   Without TLS anyone who can reach port 7700 can submit jobs. That is fine
   for a first test on a trusted network. Set up TLS before real use, see
   :doc:`security`; it takes one minute.

3. Start the daemon
-------------------

On your machine (the initiator), list your helpers with their slot counts:

.. code-block:: console

   $ corefarmd --helper buildbox1:7700=16 --helper buildbox2:7700=16 &
   [corefarmd] helper buildbox1:7700: linux/x86_64, sandbox: yes, slots: 16
   [corefarmd] helper buildbox2:7700: linux/x86_64, sandbox: yes, slots: 16
   [corefarmd] listening on /run/user/1000/corefarm.sock (local slots: 8, helpers: buildbox1:7700=16, buildbox2:7700=16, tls: no)

By default ``corefarmd`` uses all your local cores first (``--local-slots``)
and sends the overflow to helpers.

4. Build
--------

Pick a parallelism level that matches all slots combined (here 8 + 16 + 16):

.. code-block:: console

   $ cd my-project
   $ corefarm run -- make -j40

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

   $ make -j40 CC="corefarm gcc" CXX="corefarm g++"

5. Watch where jobs go
----------------------

``corefarmd`` logs one line per job:

.. code-block:: text

   [corefarmd] local src/main.c 212ms
   [corefarmd] remote buildbox1:7700 exec src/parser.c 340ms (served 12 KiB)
   [corefarmd] remote buildbox2:7700 exec src/lexer.c 298ms (served 9 KiB)
   [corefarmd] fallback src/gen.c: job used /home/me/other/x.h, which is not exported; add `exports = ["~/other"]` to [daemon] in /home/me/.config/corefarm/config.toml and restart corefarmd, or build with `corefarm run --export ~/other`

* ``local``: ran on your machine.
* ``remote ... exec``: ran in the helper's sandbox. ``served`` is how much
  data the helper had to fetch from you. The first build on a fresh helper
  ships your toolchain (tens to hundreds of MB, once); later builds only ship
  changed sources.
* ``remote ... compile``: preprocessed here, compiled on the helper.
* ``fallback``: the job ran locally, and the message says why (and, for
  files that aren't exported, what to add to the configuration file).

Set ``COREFARM_VERBOSE=1`` to have the wrapper print fallback reasons in your
build output, too.

Next steps
----------

* Secure the farm with mutual TLS: :doc:`security`.
* Run the daemon and helpers as services: :doc:`configuration/services`.
* Let jobs read headers outside your project: :option:`corefarmd --export`.
* Several repositories side by side: :ref:`project-root`.
* Reuse results of identical compiles: :doc:`cache`.
* Manage helpers centrally, with a web UI: :doc:`configuration/corefarm-coordinator`
  and :doc:`examples/team-farm`.
* Keep settings in a file instead of on the command line:
  :doc:`configuration/config-file`.
* Recipes for CMake, Ninja, autotools and more: :doc:`examples/build-systems`.
* Understand what happens under the hood: :doc:`concepts`.
