.. meta::
   :description: Distributed MSVC builds with corefarm: Visual Studio, MSBuild and
      CMake, with cl.exe or clang-cl.

Visual Studio and MSVC
======================

corefarm distributes compiles of MSVC's ``cl.exe`` and of LLVM's ``clang-cl``
in compile mode: your machine preprocesses each source with your own
compiler and options, a helper compiles the preprocessed source to a COFF
object, and your machine links as usual.

.. warning::

   The MSVC support is new. Argument handling, response files, the helper
   side with ``clang-cl`` and the result cache are tested on Linux, with
   ``clang-cl`` playing the part of ``cl.exe``. Running with the real
   ``cl.exe``, MSBuild and Visual Studio has not been tested yet. Please
   report what works and what doesn't.

What a helper needs
-------------------

A helper compiles MSVC jobs with one of these, and tells initiators which it
has (``corefarm-helper`` logs them at startup, ``corefarmd`` when it probes
the helper):

``cl.exe`` (Windows helpers)
   Only used for initiators with *exactly the same* ``cl.exe`` version and
   target architecture, so the object is the one your machine would have
   built. Start the helper from a *Developer Command Prompt* so ``cl.exe`` is
   on ``PATH``, or name it with :option:`corefarm-helper --cl`.

``clang-cl`` (any OS)
   Compiles for any Windows target:
   ``clang-cl --target=x86_64-pc-windows-msvc19.38.33135`` emulates
   ``cl.exe`` 19.38.33135, the version of the initiator's compiler. On Linux,
   install clang (``apt install clang`` provides ``clang-cl-NN``, which the
   helper finds); on Windows, LLVM. No Windows SDK or Visual Studio headers
   are needed, because the source arrives preprocessed.

``clang-cl`` objects link fine with ``cl.exe`` objects (same ABI), but they
are not byte-identical to what ``cl.exe`` produces, and their warnings look
different. Set :envvar:`COREFARM_MSVC_CLANG_CL` to ``0`` on the initiator to
use only helpers with your exact ``cl.exe``.

.. code-block:: text

   [corefarm-helper] listening on 0.0.0.0:7700 (slots: 32, sandbox: yes, network: isolated, tls: yes, msvc: clang-cl 17.0.6)
   [corefarmd] helper build1:7700: linux/x86_64, sandbox: yes, slots: 32, clang-cl 17.0.6

CMake with Ninja
----------------

From a Developer Command Prompt (``x64 Native Tools Command Prompt``),
with ``corefarmd`` running:

.. code-block:: doscon

   > start /b corefarmd.exe --helper build1:7700=32 --local-slots 8
   > cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug ^
       -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm
   > ninja -C build -j40

CMake then runs ``corefarm C:\...\cl.exe /nologo /TP ... /showIncludes
/FoCMakeFiles\app.dir\main.cpp.obj /FdCMakeFiles\app.dir\ /FS -c main.cpp``
for every source. The ``/showIncludes`` lines that Ninja reads for its
dependency tracking come from the local preprocessing step. The same works
with ``clang-cl`` as compiler (``-DCMAKE_C_COMPILER=clang-cl``).

MSBuild and Visual Studio
-------------------------

MSBuild runs the compiler named by the ``CLToolPath`` and ``CLToolExe``
properties. Point them at a copy of ``corefarm.exe`` named ``cl.exe``: when
the ``corefarm`` binary runs under the name ``cl.exe`` (or ``clang-cl.exe``),
it acts as ``corefarm cl``.

.. code-block:: doscon

   > mkdir C:\corefarm\msvc
   > copy "C:\Program Files\corefarm\corefarm.exe" C:\corefarm\msvc\cl.exe
   > msbuild app.sln /m /p:CLToolPath=C:\corefarm\msvc /p:CLToolExe=cl.exe

The copy finds the real compiler in ``PATH``, skipping itself. MSBuild puts
the selected toolset's ``bin`` directory on ``PATH`` while it builds; if the
copy still can't find ``cl.exe`` (it says so), set :envvar:`COREFARM_CL` to
the real ``cl.exe``. A hard link instead of a copy works as well.

To use corefarm from the Visual Studio IDE, set the two properties for all
projects in a ``Directory.Build.props`` next to the solution:

.. code-block:: xml

   <Project>
     <PropertyGroup Condition="'$(UseCorefarm)' != 'false'">
       <CLToolPath>C:\corefarm\msvc</CLToolPath>
       <CLToolExe>cl.exe</CLToolExe>
     </PropertyGroup>
   </Project>

Parallelism:

* With *Multi-processor Compilation* (``/MP``) MSBuild hands many sources to
  one ``cl.exe`` call. corefarm splits it into one job per source and runs up
  to :envvar:`COREFARM_MSVC_JOBS` of them at once (default: twice the number
  of CPUs), each with its own slot from ``corefarmd``.
* ``msbuild /m`` builds several projects at once; add
  ``/p:UseMultiToolTask=true`` to compile the sources of a project in
  parallel even without ``/MP``.

MSBuild's file tracking follows child processes, so it should record the
headers read by the local preprocessing step and the objects ``corefarm``
writes, and incremental builds keep working (not verified yet).

What changes in the build
-------------------------

``/Zi`` becomes ``/Z7``
   With ``/Zi`` all compiles of a project write into one shared PDB through
   ``mspdbsrv.exe``, which only works on one machine. corefarm compiles with
   ``/Z7`` instead, which puts the debug info into each object file, and
   drops ``/Fd`` and ``/FS``. The linker (``/DEBUG``) still produces the
   usual PDB for the executable, so debugging works the same. Only the
   compiler's own PDB (``vc143.pdb``) is no longer written. Local compiles of
   such sources use ``/Z7`` as well, so every object is the same no matter
   where it was compiled.

``/ZI`` (edit and continue) stays local
   The default for Debug configurations of new Visual Studio projects. Set
   :envvar:`COREFARM_MSVC_ZI` to ``z7`` to compile those with ``/Z7`` too
   (and distribute them), giving up edit and continue; or choose *Program
   Database (/Zi)* in the project settings.

Precompiled headers
   Creating one (``/Yc``) always runs locally. Sources that use one (``/Yu``)
   run locally too by default, since the ``.pch`` file only exists on your
   machine and only works with the very same compiler. With
   :envvar:`COREFARM_MSVC_PCH` set to ``expand``, corefarm compiles them
   without the precompiled header: the header is preprocessed like any other
   include. Each job is bigger, but all of them can run remotely. Code
   before the ``#include "pch.h"`` line is ignored by ``cl.exe`` with
   ``/Yu`` but compiled in this mode, so keep that line first.

Whole program optimization (``/GL``)
   ``/GL`` objects contain compiler-internal code that only the same
   ``cl.exe`` version can link (``/LTCG``). Such sources go only to helpers
   with exactly your ``cl.exe``; with ``clang-cl`` as compiler they stay
   local.

Failed remote compiles are redone locally
   If a helper reports a compile error, the source is compiled again on
   your machine with the original options, and that result counts. A
   ``clang-cl`` on a helper can never break a build that ``cl.exe`` accepts,
   and the error messages you see come from your own compiler. Real errors
   therefore cost one extra (local) compile.

What stays local
----------------

The whole invocation runs unchanged on your machine when it

* links (no ``/c``, or ``/link``, ``/Fe``),
* only preprocesses (``/E``, ``/P``, ``/EP``) or checks syntax (``/Zs``),
* creates or uses a precompiled header (``/Yc``, ``/Yu``; see above),
* uses ``/ZI``, ``/clr`` (C++/CLI), ``/ZW``, C++ modules (``/interface``,
  ``/ifcOutput``, ``/headerUnit``, ``/reference``, ...),
* writes extra files: ``/analyze``, ``/sourceDependencies``,
  ``/scanDependencies``, ``/FA``/``/Fa`` listings, ``/FR``/``/Fr`` browse
  information, ``/doc``, ``/Fm``, ``/Fx``,
* passes raw options to compiler passes (``/B1``, ``/B2``, ``/Bx``,
  ``/clang:``, ``-Xclang``) or plugins,
* has an input that isn't C or C++ (``.obj``, ``.res``, ...), or several
  sources with a ``/Fo`` that names one file.

``COREFARM_VERBOSE=1`` prints the reason. Options are case-sensitive, as in
``cl.exe``, and may start with ``/`` or ``-``. Response files (``@file``,
UTF-16 as MSBuild writes them, or UTF-8) are read like ``cl.exe`` reads them.

Result cache
------------

The :doc:`result cache <../cache>` works for MSVC compiles as well. The key
covers the compiler binary and its banner (version and target), the compile
options except preprocessor options, the language, the preprocessed source,
and the working directory when the object contains debug info. Sources that
stay local (see above) are never cached; ``/Zi`` compiles are, since they
are compiled with ``/Z7``.

Limitations
-----------

* Untested with the real ``cl.exe``, MSBuild and Visual Studio (see the
  warning above).
* Warnings in system headers that ``/external:W0`` would hide can show up
  when compiling preprocessed source, since the preprocessed file no longer
  says which header was external. With ``/WX`` such a compile fails remotely
  and is redone locally.
* The object's debug info names the helper's scratch directory as the place
  of compilation for ``cl.exe`` helpers (``clang-cl`` gets your working
  directory). Source paths are yours.
* No exec mode on Windows: a helper must have ``clang-cl`` or your
  ``cl.exe``.
