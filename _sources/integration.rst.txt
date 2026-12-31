.. meta::
   :description: Four ways to use corefarm in a C/C++ project: corefarm run, CMake
      compiler launcher, CC variable, or together with ccache.

Use corefarm in your project
============================

There are four ways. Your source code stays the same with all of them.

.. list-table::
   :header-rows: 1
   :widths: 22 20 18 20 20
   :class: wrap

   * -
     - ``corefarm run``
     - CMake launcher
     - ``CC`` and ``CXX``
     - With ccache
   * - Change in the project
     - None
     - CMake options
     - Build command
     - One variable
   * - Works on
     - Linux
     - All systems
     - All systems
     - All systems
   * - Number of jobs (``-j``)
     - Set for you
     - Set it yourself
     - Set it yourself
     - Set it yourself
   * - Summary at the end
     - Yes
     - No
     - No
     - No
   * - Plain build command and IDE button use the farm
     - No
     - Yes
     - No
     - Yes
   * - Uses the shared ccache of your team
     - No
     - No
     - No
     - Yes

**Not sure?** Use ``corefarm run``. Does your team share a ccache? Then keep it: a result
from the cache is faster than any compile.

corefarm run
------------

Put it in front of your build command:

.. code-block:: console

   $ /opt/corefarm/corefarm run -- make
   $ /opt/corefarm/corefarm run -- cmake --build build

It sets the number of jobs for make and ``cmake --build``. For plain ``ninja``, add
``-j`` yourself. An alias makes it shorter:

.. code-block:: console

   $ alias cf='/opt/corefarm/corefarm run --'
   $ cf make

For Zephyr, put it in front of ``west``. The last option turns off ccache:

.. code-block:: console

   $ /opt/corefarm/corefarm run -- west build -b <board> <app> -- -DUSE_CCACHE=0

CMake launcher
--------------

CMake puts corefarm in front of each compile:

.. code-block:: console

   $ cmake -S . -B build \
       -DCMAKE_C_COMPILER_LAUNCHER=/opt/corefarm/corefarm \
       -DCMAKE_CXX_COMPILER_LAUNCHER=/opt/corefarm/corefarm
   $ cmake --build build -j 64

CC and CXX
----------

.. code-block:: console

   $ make -j64 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"

With ccache
-----------

Your build uses ccache already? Then set one variable:

.. code-block:: console

   $ export CCACHE_PREFIX=/opt/corefarm/corefarm

ccache looks for the result first. Only new files go to the farm.

corefarm also has its own :doc:`cache <cache>`. Use one of the two, not both.

Settings for the whole team
---------------------------

Put a ``corefarm.toml`` into your repository, for example for an SDK outside of it:

.. code-block:: toml

   [daemon]
   exports = ["~/sdk-1.0"]

Then name it in :envvar:`COREFARM_CONFIGS`. See :ref:`additional-config-files`.

Check it
--------

.. code-block:: console

   $ /opt/corefarm/corefarm doctor

More: :doc:`examples/llvm`, :doc:`examples/build-systems`, :doc:`examples/ci`.
