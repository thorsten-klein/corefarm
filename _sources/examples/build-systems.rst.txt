.. meta::
   :description: Use corefarm with make, Ninja, CMake and other build systems for
      distributed C/C++ builds.

Build systems
=============

On Linux, ``corefarm run -- <your build command>`` works with every build
system. The recipes below also show the explicit wrapper, which works on every
OS and doesn't need interception.

Set ``-j`` to about the total number of slots (local plus helpers). The
examples use 64.

make
----

.. code-block:: console

   $ /opt/corefarm/corefarm run -- make -j64
   $ make -j64 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"

Recursive makes inherit both ``-j`` and the interception.

CMake with Ninja
----------------

.. code-block:: console

   $ cmake -S . -B build -G Ninja
   $ /opt/corefarm/corefarm run -- ninja -C build -j64

Or with the launcher variables, which CMake puts in front of every compile:

.. code-block:: console

   $ cmake -S . -B build -G Ninja \
       -DCMAKE_C_COMPILER_LAUNCHER=corefarm \
       -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm
   $ ninja -C build -j64

Ninja limits parallelism by itself; ``-j64`` raises it beyond the local CPU
count.

CMake with Makefiles
--------------------

.. code-block:: console

   $ cmake -S . -B build -DCMAKE_C_COMPILER_LAUNCHER=/opt/corefarm/corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=/opt/corefarm/corefarm
   $ cmake --build build -j 64

Meson
-----

.. code-block:: console

   $ meson setup build
   $ /opt/corefarm/corefarm run -- meson compile -C build -j 64

Or, explicitly:

.. code-block:: console

   $ CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++" meson setup build
   $ meson compile -C build -j 64

Autotools
---------

.. code-block:: console

   $ ./configure CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"
   $ make -j64

With interception, run ``configure`` normally; its test compiles are tiny and
mostly not ``-c`` jobs anyway:

.. code-block:: console

   $ ./configure
   $ /opt/corefarm/corefarm run -- make -j64

The Linux kernel
----------------

.. code-block:: console

   $ make defconfig
   $ /opt/corefarm/corefarm run -- make -j64

Kernel builds use many host tools and generated headers inside the source
tree. Those are part of the project, so sandboxed compiles see them.

Cargo projects with C dependencies
----------------------------------

The ``cc`` crate calls the C compiler named in ``CC``:

.. code-block:: console

   $ CC="/opt/corefarm/corefarm cc" CXX="/opt/corefarm/corefarm c++" cargo build --release

Bazel, Buck and other hermetic build tools
------------------------------------------

These sandbox actions themselves and often call compilers through wrapper
scripts. ``corefarm run`` usually works (the interception follows the whole
process tree), but those tools have their own remote execution protocols that
fit them better.

ccache
------

Put ccache in front, so cache hits never leave your machine:

.. code-block:: console

   $ CCACHE_PREFIX=/opt/corefarm/corefarm make -j64 CC="ccache gcc" CXX="ccache g++"

``CCACHE_PREFIX`` makes ccache call ``corefarm gcc ...`` on cache misses.
