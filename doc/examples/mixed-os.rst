Mixed operating systems
=======================

Helpers serve initiators on any OS in **compile mode**: the initiator
preprocesses, the helper compiles. With clang on both sides, one Linux build
server can compile for Linux, macOS and Windows developers.

How the target is chosen
------------------------

Each job carries the target triple of the initiator's compiler (from
``-dumpmachine``). The helper decides:

.. list-table::
   :header-rows: 1

   * - Helper's compiler
     - Job's target
     - Result
   * - any
     - same as the helper's
     - compiled as-is
   * - clang, and the initiator uses clang
     - different
     - compiled with ``--target=<triple>``
   * - gcc
     - different
     - rejected; the initiator compiles locally

Cross-compiling needs no target headers or SDK on the helper, because the
source arrives already preprocessed.

Example: Linux helper for macOS developers
------------------------------------------

On the Linux build server (clang installed, for example
``apt install clang``):

.. code-block:: console

   $ corefarm-helper --listen 0.0.0.0:7700 --slots 32 --tls /etc/corefarm/tls

On a Mac:

.. code-block:: console

   $ corefarmd --helper build1:7700=32 --tls ~/.config/corefarm/tls &
   $ make -j40 CC="corefarm clang" CXX="corefarm clang++"

The log shows compile-mode jobs:

.. code-block:: text

   [corefarmd] remote build1:7700 compile src/main.c 310ms

Example: Windows developers
---------------------------

With LLVM installed (``clang.exe`` on ``PATH``):

.. code-block:: doscon

   > start /b corefarmd.exe --helper build1:7700=32
   > cmake -S . -B build -G Ninja -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ ^
       -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm
   > ninja -C build -j40

MinGW gcc works as well, but only with helpers that have the same MinGW gcc.
For MSVC ``cl.exe`` and ``clang-cl``, see :doc:`visual-studio`: any helper
with ``clang-cl`` can compile for them.

Same compiler versions
----------------------

Without clang retargeting, the helper uses its own compiler of the same name.
A different version can produce different code without any error, so keep
helpers and initiators on the same compiler version, or use exec mode (Linux),
which always uses the initiator's compiler.
