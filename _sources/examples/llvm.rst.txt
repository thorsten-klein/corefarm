.. meta::
   :description: How to build LLVM and Clang faster on several machines with corefarm.

How to build LLVM
=================

LLVM has thousands of C++ files, so it gains a lot from a farm. You need git, CMake,
Ninja, a C++ compiler, and a :doc:`working farm <../getting-started>`.

1. Get the source, but not in ``/tmp``. Helpers can't read files there.

   .. code-block:: console

      $ git clone --depth 1 https://github.com/llvm/llvm-project.git
      $ cd llvm-project

2. Configure it:

   .. code-block:: console

      $ cmake -S llvm -B build -G Ninja \
          -DCMAKE_BUILD_TYPE=Release \
          -DLLVM_ENABLE_PROJECTS=clang \
          -DLLVM_PARALLEL_LINK_JOBS=2

   Linking runs on your machine and needs much memory. The last option allows only two
   links at the same time.

3. Build it:

   .. code-block:: console

      $ /opt/corefarm/corefarm run -- cmake --build build

The summary at the end shows how many files the helpers compiled. If it shows 0 remote
jobs, run ``/opt/corefarm/corefarm doctor``.

Do you build LLVM often? Turn on the :doc:`result cache <../cache>`.
