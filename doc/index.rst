.. title:: corefarm: distributed C/C++ builds on idle cores

.. meta::
   :description: corefarm spreads the compile jobs of make, Ninja and CMake over the idle
      CPU cores in your network. With sandbox, result cache and web UI, for Linux and
      Windows.

corefarm
========

**Turn the idle CPU cores on your network into one big build machine.**

corefarm spreads the compile jobs of your build across helper machines on
your network. Your build system stays the same: make, Ninja, CMake and
friends still decide *what* to build and in which order. corefarm only changes
*where* each compile runs.

.. code-block:: console

   $ /opt/corefarm/corefarm run -- make -j64                        # Linux: intercepts every compiler call
   $ make -j64 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"   # any OS: explicit wrapper

Highlights
----------

Little to configure
   Start helpers, run ``corefarm init`` once, build. ``corefarm doctor``
   checks the setup and prints the fix for anything that keeps jobs local
   (:doc:`configuration/doctor`). Nothing to declare per project and nothing
   to keep in sync with your build.

Local first
   Your own cores fill up first; helpers take the overflow.

Never breaks your build
   Any problem (helper down, network gone, daemon not running, a job touching
   files it may not see) falls back to running that one job locally.

No toolchain on helpers (Linux)
   Jobs run in a sandbox on the helper that sees your machine's compiler,
   headers and sources, fetched on demand and cached by content.

Cross-platform
   Linux, macOS and Windows binaries all speak the same protocol. Any helper
   with clang can compile for any initiator's target, MSVC included
   (:doc:`examples/visual-studio`).

One place to steer the farm
   An optional :doc:`coordinator <configuration/corefarm-coordinator>` finds
   helpers for you, shares them fairly between builds, shows every build as a
   live timeline in a web UI with login, and lets you change donated cores,
   pools, priorities and limits at runtime.

Result cache
   Identical compiles are answered from a local :doc:`cache <cache>` with
   ccache-style keys, optionally backed by a shared cache server that CI
   fills for the whole team.

More than compiles
   Code generators and other tools run on helpers too, and :doc:`task files
   <tasks>` distribute work without a build system, such as shader
   compilation or test shards.

.. note::

   corefarm is a preview (milestone M8). Exec mode, interception and the
   sandbox are Linux only; macOS and Windows use compile mode. See
   :doc:`roadmap`.

.. toctree::
   :maxdepth: 2
   :caption: User guide

   getting-started
   integration
   concepts
   comparison
   benchmark
   installation
   cache
   tasks
   security
   updates

.. toctree::
   :maxdepth: 2
   :caption: Configuration

   configuration/doctor
   configuration/corefarm
   configuration/corefarmd
   configuration/corefarm-helper
   configuration/corefarm-coordinator
   configuration/config-file
   configuration/environment
   configuration/services

.. toctree::
   :maxdepth: 2
   :caption: Examples

   examples/single-machine
   examples/build-systems
   examples/llvm
   examples/team-farm
   examples/mixed-os
   examples/visual-studio
   examples/code-generators
   examples/ci
   examples/cloud-bursting

.. toctree::
   :maxdepth: 1
   :caption: Reference

   troubleshooting
   development
   roadmap
