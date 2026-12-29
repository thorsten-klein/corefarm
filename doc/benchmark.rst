.. meta::
   :description: Benchmark of corefarm: build time of a C++ project on one PC, with one
      helper, and with the result cache.

Benchmark
=========

How long does a full build of `Catch2 <https://github.com/catchorg/Catch2>`__ take? It
has 164 C++ files. Shorter is better:

.. only:: html

   .. image:: assets/benchmark.svg
      :alt: Build time: one PC 35.1 s, PC and one helper 20.6 s, result cache 2.7 s
      :width: 100%

.. list-table::
   :header-rows: 1

   * - Build
     - Median
     - Fastest and slowest
     - Speed
   * - One PC
     - 35.1 s
     - 23.6 to 38.6 s
     - 1×
   * - PC and one helper
     - 20.6 s
     - 19.5 to 24.0 s
     - 1.7×
   * - Result cache, nothing changed
     - 2.7 s
     - 2.3 to 4.4 s
     - 13×

With one helper of the same size, about 2× is the limit. More helpers and bigger projects can
gain more. Small projects gain less.

The PC is a laptop. Alone, its first builds took 24 s and later ones about 36 s.
With the helper, the time stayed almost the same.

How we measured
---------------

* **PC:** AMD Ryzen 7 8840HS, 16 threads, Ubuntu 24.04 in WSL 2, GCC 13.3.
* **Helper:** AMD Ryzen 7 5800H, 16 slots, in the same local network, with TLS.
* 10 full builds of each kind, in turns, in December 2026.
* The helper already had the compiler in its cache.

Try it yourself
---------------

.. code-block:: console

   $ git clone --depth 1 --branch v3.8.1 https://github.com/catchorg/Catch2.git
   $ cd Catch2
   $ cmake -B build -DCMAKE_BUILD_TYPE=Release -DCATCH_DEVELOPMENT_BUILD=ON -DCATCH_ENABLE_WERROR=OFF
   $ time make -C build -j16
   $ make -C build clean
   $ time /opt/corefarm/corefarm run -- make -C build -j32

Use your number of cores for the first ``-j``, and all cores of the farm for the second.
For the cache, set ``COREFARM_CACHE=1`` and build twice.
