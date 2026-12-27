corefarm
========

**Turn the idle CPU cores on your network into one big build machine.**

corefarm spreads the compile jobs of your build across helper machines on
your network. Your build system stays the same: make, Ninja, CMake and
friends still decide *what* to build and in which order. corefarm only changes
*where* each compile runs.

.. code-block:: console

   $ corefarm run -- make -j64                        # Linux: intercepts every compiler call
   $ make -j64 CC="corefarm gcc" CXX="corefarm g++"   # any OS: explicit wrapper

Highlights
----------

No config files
   Start a helper, start the daemon, build. Nothing to declare and nothing to
   keep in sync with your build.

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
   with clang can compile for any initiator's target.

.. note::

   corefarm is a preview (milestone M3). Exec mode, interception and the
   sandbox are Linux only; macOS and Windows use compile mode. See
   :doc:`roadmap`.

.. toctree::
   :maxdepth: 2
   :caption: User guide

   getting-started
   concepts
   installation
   security

.. toctree::
   :maxdepth: 2
   :caption: Configuration

   configuration/corefarm
   configuration/corefarmd
   configuration/corefarm-helper
   configuration/environment
   configuration/services

.. toctree::
   :maxdepth: 2
   :caption: Examples

   examples/single-machine
   examples/build-systems
   examples/team-farm
   examples/mixed-os
   examples/code-generators

.. toctree::
   :maxdepth: 1
   :caption: Reference

   troubleshooting
   development
   roadmap
