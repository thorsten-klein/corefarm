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
     - any
     - only helpers with the same GCC release get the job (see
       :ref:`toolchain-matching`)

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

Example: Windows developers with a cross-GCC SDK
------------------------------------------------

Embedded projects often build with a prefixed cross GCC from a vendor SDK
(``arm-none-eabi-gcc``, ``riscv64-unknown-elf-gcc``, ...). Developers on
Windows use the Windows build of the SDK; Linux helpers need the Linux build
of **the same SDK release**. Helpers can keep several releases side by side.

On each Linux helper, unpack the SDK releases you use, for example to
``/opt/sdk-1.0`` and ``/opt/sdk-1.1``, and let the helper find them:

.. code-block:: toml

   # /etc/corefarm/config.toml on the helper
   [helper]
   listen = "0.0.0.0:7700"
   tls = "/etc/corefarm/tls"
   toolchain_dirs = ["/opt"]          # finds /opt/*/bin/*-gcc and /opt/*/*/bin/*-gcc
   # or name drivers one by one:
   # toolchains = ["/opt/sdk-1.0/bin/arm-none-eabi-gcc", "~/sdk-1.1/bin/arm-none-eabi-gcc"]

Check what it found:

.. code-block:: console

   $ corefarm-helper --list-toolchains
   gcc 11.4.0 for x86_64-linux-gnu ((Ubuntu 11.4.0-1ubuntu1~22.04) 11.4.0, C/C++) at /usr/bin/gcc
   arm-none-eabi-gcc 12.2.1 for arm-none-eabi ((Example SDK 1.0) 12.2.1 20221205, C/C++) at /opt/sdk-1.0/bin/arm-none-eabi-gcc
   arm-none-eabi-gcc 13.2.1 for arm-none-eabi ((Example SDK 1.1) 13.2.1 20231009, C/C++) at /opt/sdk-1.1/bin/arm-none-eabi-gcc

On the Windows machine, compare with your compiler's first ``--version``
line; it must be the same after the program name:

.. code-block:: doscon

   > arm-none-eabi-gcc --version
   arm-none-eabi-gcc.exe (Example SDK 1.0) 12.2.1 20221205

Then build through corefarm as usual, for example with CMake and Ninja:

.. code-block:: doscon

   > start /b corefarmd.exe --helper build1:7700=32 --tls %APPDATA%\corefarm	ls
   > cmake -S . -B build -G Ninja -DCMAKE_TOOLCHAIN_FILE=cmake/arm-none-eabi.cmake ^
       -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm
   > ninja -C build -j40

What to expect:

* Compiles go to helpers with the same SDK release; a helper with only
  SDK 1.1 never gets an SDK 1.0 compile (see :ref:`toolchain-matching`).
* ``--specs=nano.specs`` and other specs files of the SDK work; the helper
  uses its own copy from the same release (see :ref:`specs-files`).
* Response files that CMake writes for long command lines are expanded, so
  those compiles are distributed too.
* Assembler sources (``.S``, ``.s``) and linking run locally.
* If no helper has your SDK release, the build still works locally, and
  ``COREFARM_VERBOSE=1`` shows why:
  ``corefarm: src/main.c: no helper has arm-none-eabi-gcc 12.2.1 for
  arm-none-eabi; running locally``.

Same compiler versions
----------------------

GCC compiles only go to helpers with the same GCC release (see
:ref:`toolchain-matching`). With clang, the helper uses its own clang of the
same name and retargets it, so keep clang versions in step, or use exec mode
(Linux), which always uses the initiator's compiler.
