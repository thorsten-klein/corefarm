init, doctor and auto-start
===========================

Three things make the first build work without reading the rest of this
documentation: ``corefarm init`` writes the configuration, ``corefarm
doctor`` checks it and explains where jobs would go, and ``corefarmd`` starts
by itself when a build needs it.

corefarm init
-------------

.. code-block:: text

   corefarm init [OPTIONS]

Writes the config file for this user (``$COREFARM_CONFIG``, else
``~/.config/corefarm/config.toml``; Windows: ``%APPDATA%\corefarm\config.toml``),
then runs ``corefarm doctor``. In a terminal it asks for what the options
don't say; ``--yes`` asks nothing.

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Option
     - Meaning
   * - ``--coordinator HOST:PORT``
     - Get helpers from a coordinator. Repeat for standbys.
   * - ``--helper HOST:PORT[=N]``
     - A helper and its slot count. Repeatable.
   * - ``--join BUNDLE``
     - Set up TLS (and defaults) from a farm bundle, see :ref:`init-join`.
   * - ``--tls DIR``
     - Use the TLS files in ``DIR`` (``ca.pem``, ``initiator.pem``, ``initiator.key``).
   * - ``--export DIR``
     - Let sandboxed jobs read ``DIR``: SDKs, toolchains or sibling repositories
       outside the project. Repeatable.
   * - ``--cache``
     - Turn the local :doc:`result cache <../cache>` on.
   * - ``--cache-remote URL``
     - Use a shared cache server (turns the cache on).
   * - ``--local-slots N``
     - Jobs that run on this machine before helpers get work.
   * - ``--service`` / ``--no-service``
     - Install and start ``corefarmd`` as a systemd user unit (Linux), or don't.
       Without it, ``corefarmd`` is started on demand (see below).
   * - ``--force``
     - Replace an existing config file. The old one is kept as ``config.toml.bak``.
   * - ``--print``
     - Only print the file that would be written.
   * - ``--no-doctor``
     - Don't run ``corefarm doctor`` at the end.

An existing config file is never replaced without ``--force``; ``init`` shows
how it would change (a line diff) and exits with code 1. When a ``corefarmd``
is running with the old settings, ``init`` stops it so the next build starts
one with the new file (or restarts the systemd unit).

.. _init-join:

Farm bundles
~~~~~~~~~~~~

``--join`` takes what a farm admin hands out to developers: a directory, or a
``.tar``, ``.tar.gz``/``.tgz`` or ``.zip`` archive (unpacked with the system's
``tar``, or ``unzip`` for ``.zip`` on Unix), containing at the top or one
directory down:

* ``ca.pem``, ``initiator.pem``, ``initiator.key``: copied to
  ``~/.config/corefarm/tls`` (the key with mode 0600), and ``[daemon] tls``
  points there;
* optionally ``config.toml``: its ``[daemon]`` settings (``coordinator``,
  ``helpers``, ``pool``, ``local_slots``, ``exports``, ``remote_tools``) and
  ``[cache]`` settings (``enabled``, ``remote``, ``remote_token``,
  ``remote_read_only``) become defaults; command line options win.

An admin creates one with the farm CA, for example:

.. code-block:: console

   $ /opt/corefarm/corefarmd gen-certs farm-tls
   $ mkdir bundle && cp farm-tls/{ca.pem,initiator.pem,initiator.key} bundle/
   $ printf '[daemon]\ncoordinator = "coord.example.com:7690"\n' > bundle/config.toml
   $ tar cf farm-bundle.tar bundle

Never put ``ca.key`` into a bundle.

corefarm doctor
---------------

.. code-block:: text

   corefarm doctor [--json] [--no-start] [--jobs N] [-- COMMAND [ARGS...]]

Prints one line per check, ``✓`` (fine), ``·`` (information), ``!``
(warning) or ``✗`` (keeps jobs from going to helpers), each problem with the
command to run or the config lines to add. The exit code is 1 when any check
is ``✗``. ``--json`` prints the same as JSON: ``{"ok": bool, "checks":
[{"section", "level", "title", "detail", "fix"}]}``.

What it checks:

* **Configuration**: which config file is used, and whether it is valid.
* **corefarmd**: running (and the same version), else started in the
  background unless ``--no-start`` or auto-start is off; how to start it.
* **Helpers**: each helper's platform, slots, sandbox and MSVC toolchains, or
  why it can't be used (unreachable, paused, protocol mismatch); the
  coordinator connection; whether exec mode is possible; how many local and
  helper slots there are and which ``-j`` makes jobs reach the helpers.
* **TLS**: the files of ``[daemon] tls`` exist, load, and the certificates
  haven't expired (warning 30 days before); a warning when helpers on other
  machines are used without TLS.
* **Result cache**: on or off, the directory writable, the shared server
  reachable.
* **Builds**: interception available (Linux), ``corefarmd`` found for
  auto-start, and whether this machine could run sandboxed jobs as a helper.

With a command after ``--``:

* **A compiler command** (``gcc -c src/a.c -o a.o``) is analyzed without
  running it: recognized or not, compile or exec mode, would it go to a
  helper. The source is preprocessed (without writing dependency files) to
  list the files the compile reads; ``corefarmd`` says which of them a
  sandboxed job could not read, and doctor prints the ``[daemon] exports``
  line to add. It suggests the repository root of each file (nearest
  ``.git``), the prefix of a toolchain in a ``bin`` directory, or the file's
  directory.
* **A build command** (``make -j8``, Linux) runs with interception in trace
  mode: every intercepted program runs **locally** and is recorded, and the
  build is stopped after ``--jobs`` compile jobs (default 3). Those are
  analyzed as above. When the build runs no compiler corefarm intercepts,
  doctor says why that usually happens.

.. code-block:: console

   $ /opt/corefarm/corefarm doctor -- arm-none-eabi-gcc -I ../sdk/include -c src/main.c -o build/main.o

   Command
     ✓ arm-none-eabi-gcc src/main.c: recognized, would run on a helper in compile mode
         directory: /home/me/firmware
         the helper needs `arm-none-eabi-gcc` for target arm-none-eabi in its PATH
     · 3 files it reads are not exported (only matters for exec mode)
         ...

Starting corefarmd automatically
--------------------------------

When the wrapper, ``corefarm run`` or ``corefarm doctor`` finds no
``corefarmd``, it starts one: in the background, detached from the terminal,
as the same user, with the same config file and endpoint
(:envvar:`COREFARM_SOCKET`). Its output goes to
``$XDG_STATE_HOME/corefarm/corefarmd.log`` (``~/.local/state/corefarm``;
Windows: ``%LOCALAPPDATA%\corefarm``), rotated at 10 MB. ``corefarm run``
does this once before the build starts.

* Only one process starts it: the others wait for its socket (lock file
  ``corefarmd.start.lock`` in the same directory, up to 10 s).
* When starting fails, nobody tries again for a minute (``corefarmd.failed``
  holds the reason), so a broken setup doesn't start a daemon per compile.
  The build summary then says ``corefarmd not reachable ...: auto-start failed:
  ...`` with the log location.
* ``corefarmd`` is looked up next to ``corefarm``, then in ``PATH``.
* Turn it off with ``COREFARM_AUTOSTART=0`` or in the config file:

  .. code-block:: toml

     [daemon]
     autostart = false

  Without auto-start, the fallback reason says how to start ``corefarmd``.

A daemon started this way keeps running until you stop it. To have it
managed by systemd instead, run ``corefarm init --service`` (see
:doc:`services`).

Build labels
------------

``corefarm run`` and ``corefarm tasks`` give each build a label: the project
directory's name (nearest ``.git``), the working directory and the command.
Wrappers pass it to ``corefarmd`` (in :envvar:`COREFARM_BUILD`), which reports
it with each job. The coordinator groups the jobs of one ``corefarm run`` into
one build, even across pauses, and shows the label in the Builds table; the
API (``/api/state``, ``/api/builds/ID``) and ``builds.csv`` have ``label``,
``project``, ``cwd`` and ``command``. Jobs of builds started without
``corefarm run`` are grouped by pauses as before.
