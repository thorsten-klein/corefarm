Distributing other tools
========================

In exec mode, corefarm can run *any* program on a helper, not just compilers:
the sandbox gives it your file system, and corefarm brings back the files it
writes. Use this for slow, parallel build steps such as code generators,
shader compilers or asset converters.

Which tools qualify
-------------------

A tool is a good fit if it

* reads its inputs from files and writes its outputs to files inside the
  project,
* doesn't depend on the network, running services, the current time, or
  devices,
* takes long enough per call (say, over 200 ms) to be worth sending.

corefarm checks the file side automatically: if the tool reads unexported
files or writes outside the project, the job runs locally. It can't check
network use or side effects, so only list tools you know.

Example: protobuf
-----------------

.. code-block:: console

   $ /opt/corefarm/corefarm run --exec protoc -- make -j64

Each ``protoc`` call in the build runs on a helper. ``protoc`` itself and its
libraries come from your machine through the sandbox; helpers need nothing
installed.

Example: several tools
----------------------

.. code-block:: console

   $ /opt/corefarm/corefarm run --exec protoc,flatc,glslangValidator -- ninja -C build -j64

To allow the same tools for every build, list them once in the
:doc:`configuration file <../configuration/config-file>` instead
(see :ref:`remote-tools`):

.. code-block:: toml

   [daemon]
   remote_tools = ["protoc", "flatc", "glslangValidator"]

Without ``corefarm run``
------------------------

Wrap the tool in your build files and list it in :envvar:`COREFARM_EXEC`:

.. code-block:: make

   PROTOC := corefarm protoc

   %.pb.cc %.pb.h: %.proto
   	$(PROTOC) --cpp_out=. $<

.. code-block:: console

   $ COREFARM_EXEC=protoc make -j64

Example: a shell script
-----------------------

Scripts work too, as long as everything they call follows the rules above:

.. code-block:: console

   $ COREFARM_EXEC=sh /opt/corefarm/corefarm sh -c './gen-tables.sh > src/tables.c'

The log line shows where it ran:

.. code-block:: text

   [corefarmd] remote build1:7700 exec sh ./gen-tables.sh > src/tables.c 412ms (served 3 KiB)

Not suitable
------------

* Linkers for very large outputs: they work, but transferring the result often
  takes longer than linking locally.
* Test runners: tests often use the network, temp files outside the project,
  or timing.
* Anything that installs, downloads or talks to servers.
