Configuration file
==================

You don't need a configuration file. Every setting has a default, and every
program can be configured completely on the command line. A file is handy
for settings you'd otherwise repeat in service units or shell profiles, or to
configure a machine once for all users.

One file holds the settings of all programs, each in its own section:

.. list-table::
   :header-rows: 1
   :widths: 20 30 50

   * - Section
     - Read by
     - Settings for
   * - ``[daemon]``
     - ``corefarmd``
     - the initiator daemon, see :doc:`corefarmd`
   * - ``[helper]``
     - ``corefarm-helper``
     - the helper, see :doc:`corefarm-helper`
   * - ``[cache]``
     - ``corefarm``
     - the result cache and the shared cache client, see :doc:`../cache`
   * - ``[coordinator]``
     - ``corefarm-coordinator``
     - the coordinator, see :doc:`corefarm-coordinator`

Each program reads only its own section, so the same file can be shared by
all programs on a machine. The exceptions are on the initiator: ``corefarm``
also reads ``[daemon] socket``, ``[daemon] remote_tools``, ``[daemon] exclude``
and, for the shared cache's CA, ``[daemon] tls``.

Where it is read from
---------------------

The first file that exists wins:

1. the file named by :envvar:`COREFARM_CONFIG`. If it is set, no other file
   is considered,
2. the user's file: ``$XDG_CONFIG_HOME/corefarm/config.toml``, else
   ``~/.config/corefarm/config.toml`` (Windows: ``%APPDATA%\corefarm\config.toml``),
3. ``/etc/corefarm/config.toml`` (Unix only).

``corefarmd``, ``corefarm-helper`` and ``corefarm-coordinator`` also accept
``--config FILE``. Then they read only that file.

.. _additional-config-files:

Additional files
----------------

:envvar:`COREFARM_CONFIGS` names more files, separated by ``:`` (Windows:
``;``). They are merged with the file found above. For example, a project can
keep its own settings in its repository:

.. code-block:: toml

   # my-project/corefarm.toml
   [daemon]
   exports = ["$HOME/sdk-1.0", "$COREFARM_CONFIG_DIR/../shared"]
   remote_tools = ["protoc"]
   exclude = ["$COREFARM_CONFIG_DIR/scripts/*"]

.. code-block:: console

   $ export COREFARM_CONFIGS=$PWD/corefarm.toml
   $ /opt/corefarm/corefarm run -- make -j64

* **Lists add up**, for example ``exports``, ``remote_tools``, ``exclude``,
  ``helpers`` and ``project_markers``.
* **For all other settings, the first file wins**: your own file, then the
  additional files in their order. So a project can give defaults, and you can
  override them. This is also true for ``coordinator``: a project can't add its
  coordinator to yours.
* Each file must exist and be valid, see `Errors`_.
* A running ``corefarmd`` keeps the settings it started with. Restart it after a
  change. For projects with different settings, give each its own
  :envvar:`COREFARM_SOCKET`.

``corefarm doctor`` shows the files in use.

Precedence
----------

Command line options override the file, and the file overrides the built-in
defaults. For list settings, the command line *replaces* the list from the
file instead of adding to it:

* ``corefarmd --helper ...`` replaces ``[daemon] helpers``,
* ``corefarmd --export ...`` replaces ``[daemon] exports``,
* ``corefarm-helper --schedule ...`` replaces ``[helper] schedule``.

``corefarm run --exec`` and :envvar:`COREFARM_EXEC` *add* to
``[daemon] remote_tools``.

For the result cache, the ``COREFARM_CACHE*`` environment variables override
the ``[cache]`` section.

Errors
------

The file uses `TOML <https://toml.io>`_. Unknown sections and keys are
errors, so a typo such as ``local_slot`` is reported instead of being
silently ignored.

* ``corefarmd``, ``corefarm-helper`` and ``corefarm-coordinator`` refuse to
  start if the file can't be read or is invalid, or if
  :envvar:`COREFARM_CONFIG` or :envvar:`COREFARM_CONFIGS` names a file that
  doesn't exist.
* ``corefarm`` (the wrapper) uses its defaults if one of the files is broken, so
  a bad file never breaks a build.

.. _config-paths:

Paths
-----

In every path setting (``exports``, ``remote_tools``, ``exclude``, ``tls``, ``socket``, ``workdir``,
``dir``, ``remote_ca``, ``state``, ``users``, ``clang_cl``, ``cl``), a
leading ``~`` stands for the home directory and ``$VAR`` or ``${VAR}`` for an
environment variable of the program reading the file, so one file can be
shared by a team (``exports = ["~/sdk-1.0"]``). Unset variables are left as
written. Relative paths are relative to the program's working directory.

If an entry of ``exports`` is a link, jobs can read the link and what it points to
(``exports = ["/etc/resolv.conf"]``).

``$COREFARM_CONFIG_DIR`` stands for the directory of the file it is written in. So a
file in a repository can name other files there, wherever the repository is. It works
in every setting. With several files, each one has its own directory.

Example
-------

Every setting, with the default where there is one. All of them are
optional; a real file usually needs a handful.

.. code-block:: toml

   [daemon]
   # socket = "/run/user/1000/corefarm.sock"   # see corefarmd --socket
   local_slots = 8                             # default: number of CPUs
   helpers = ["buildbox1:7700=16", "buildbox2:7700"]   # host:port[=slots], default slots 4
   coordinator = ["coord.example.com:7690", "coord2.example.com:7690"]   # or one string
   pool = "default"
   priority = 1
   exports = ["~/sdk"]                         # ~ and $VAR are expanded
   tls = "~/.config/corefarm/tls"
   auto_export_toolchain = true                # export the compiler's installation
   project_markers = []                        # extra project root markers
   detect_workspace = true                     # several repos side by side = one project
   timeout = 300                               # cap for one remote attempt, seconds
   allow_network = false                       # ask helpers for network access
   remote_tools = ["protoc", "/usr/bin/glslc"] # names or paths; default: none
   exclude = ["*/scripts/bin/*"]               # never touch these; default: none
   stall_timeout = 10                          # no heartbeat for this long: helper stopped
   speculate = true                            # also run late remote jobs locally
   straggler_secs = 30                         # late after max(this, 4 x median)
   retry_failed_locally = true                 # rerun remote failures locally
   toolchain_match = "version"                 # or "exact"
   autostart = true                            # start corefarmd on demand

   [helper]
   listen = "0.0.0.0:7700"                     # default: 127.0.0.1:7700
   slots = 15                                  # default: number of CPUs minus 1
   workdir = "/var/lib/corefarm"               # default: $TMPDIR/corefarm-helper
   cache_size_mb = 10240
   tls = "/etc/corefarm/tls"
   timeout = 600
   no_sandbox = false
   coordinator = "coord.example.com:7690"
   pool = "default"
   name = "build1"                             # default: host name
   advertise = "build1.example.com:7700"
   schedule = ["18:00-08:00"]                  # default: always
   max_load = 0.8                              # default: no limit
   allow_network = false                       # grant network access on request
   clang_cl = "/usr/bin/clang-cl-18"           # default: search PATH; "none" to disable
   cl = "none"                                 # default: cl.exe from PATH (Windows)
   toolchains = ["/opt/sdk-1.0/bin/arm-none-eabi-gcc", "~/sdk-1.1/bin/arm-none-eabi-gcc"]
   toolchain_dirs = ["/opt", "~/sdks"]         # default: none (PATH is always searched)

   [cache]
   enabled = true                              # default: false
   dir = "/home/me/.cache/corefarm/results"
   size_mb = 5120
   remote = "https://cache.example.com:7710"   # default: none
   remote_token = "..."
   remote_read_only = true                     # default: false
   remote_ca = "/home/me/.config/corefarm/tls/ca.pem"   # default: ca.pem in [daemon] tls

   [coordinator]
   listen = "0.0.0.0:7690"
   ui = "127.0.0.1:7680"
   tls = "/etc/corefarm/tls"
   state = "/var/lib/corefarm/coordinator.json"
   users = "/etc/corefarm/users.toml"          # default: no login
   history_jobs = 50000
   scale_up = "/usr/local/bin/add-helpers"     # default: none
   scale_down = "/usr/local/bin/remove-helper"
   scale_up_after_secs = 60
   scale_down_idle_mins = 15
   scale_interval_secs = 120

Reference
---------

``[daemon]``
~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 18 22 60

   * - Key
     - Type
     - Same as
   * - ``socket``
     - string
     - :option:`corefarmd --socket`. ``corefarm`` reads it too, so the
       wrapper finds the daemon. :envvar:`COREFARM_SOCKET` takes precedence
       for both.
   * - ``local_slots``
     - integer
     - :option:`corefarmd --local-slots`
   * - ``helpers``
     - list of strings
     - :option:`corefarmd --helper`, one ``host:port[=slots]`` per entry
   * - ``coordinator``
     - string or list of strings
     - :option:`corefarmd --coordinator`; a list is tried in order
   * - ``pool``
     - string
     - :option:`corefarmd --pool`
   * - ``priority``
     - integer
     - :option:`corefarmd --priority`
   * - ``exports``
     - list of paths
     - :option:`corefarmd --export`. Each directory must exist.
   * - ``auto_export_toolchain``
     - boolean
     - Export the installation of the compiler an exec job runs, and its
       sysroot (default: ``true``). See :ref:`export-policy`.
   * - ``project_markers``
     - list of strings
     - File or directory names that mark a project root, checked after
       ``.corefarm-root`` (default: none). See :ref:`project-root`.
   * - ``detect_workspace``
     - boolean
     - Treat a directory holding several git repositories as one project
       (default: ``true``). See :ref:`project-root`.
   * - ``tls``
     - path
     - :option:`corefarmd --tls`
   * - ``timeout``
     - integer (seconds)
     - :option:`corefarmd --timeout`
   * - ``allow_network``
     - boolean
     - :option:`corefarmd --allow-network`
   * - ``auto_update``
     - boolean
     - Install newer builds the coordinator offers and restart when idle.
       Default: only when an admin :ref:`asks for it <upgrade-button>`.
       ``false``: never. See :doc:`../updates`.
   * - ``update_version``
     - string
     - Only run this version, if the coordinator has it (pin or roll back).
       See :ref:`pinning-updates`.
   * - ``remote_tools``
     - list of strings
     - Read by ``corefarm``, not ``corefarmd``. Programs besides compilers,
       by file name, that ``corefarm run`` intercepts and that may run on
       helpers in exec mode; all other programs run locally. Same as
       :option:`corefarm run --exec`, which adds to this list. See
       :ref:`remote-tools`.
   * - ``remote_tests``
     - list of commands
     - Read by ``corefarm``. Test commands that may run on helpers, such as
       ``[["python3", "-m", "pytest"]]``. A failed test is not run again on your
       machine. See :ref:`remote-tests`.
   * - ``toolchain_match``
     - string
     - :option:`corefarmd --toolchain-match`: ``"version"`` (default) or
       ``"exact"``
   * - ``autostart``
     - boolean
     - Read by ``corefarm``. Start ``corefarmd`` in the background when a
       build needs it and it isn't running (default: ``true``). See
       :doc:`doctor`; :envvar:`COREFARM_AUTOSTART` overrides it.

``[helper]``
~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 18 22 60

   * - Key
     - Type
     - Same as
   * - ``listen``
     - string
     - :option:`corefarm-helper --listen`
   * - ``slots``
     - integer
     - :option:`corefarm-helper --slots`
   * - ``workdir``
     - path
     - :option:`corefarm-helper --workdir`
   * - ``cache_size_mb``
     - integer (MB)
     - :option:`corefarm-helper --cache-size`
   * - ``tls``
     - path
     - :option:`corefarm-helper --tls`
   * - ``revoked``
     - path
     - :option:`corefarm-helper --revoked`
   * - ``timeout``
     - integer (seconds)
     - :option:`corefarm-helper --timeout`
   * - ``no_sandbox``
     - boolean
     - :option:`corefarm-helper --no-sandbox`
   * - ``coordinator``
     - string or list of strings
     - :option:`corefarm-helper --coordinator`; a list is tried in order
   * - ``pool``
     - string
     - :option:`corefarm-helper --pool`
   * - ``name``
     - string
     - :option:`corefarm-helper --name`
   * - ``advertise``
     - string
     - :option:`corefarm-helper --advertise`
   * - ``schedule``
     - list of strings
     - :option:`corefarm-helper --schedule`, one ``HH:MM-HH:MM`` window per
       entry
   * - ``max_load``
     - number
     - :option:`corefarm-helper --max-load`
   * - ``allow_network``
     - boolean
     - :option:`corefarm-helper --allow-network`
   * - ``clang_cl``
     - string
     - :option:`corefarm-helper --clang-cl`
   * - ``cl``
     - string
     - :option:`corefarm-helper --cl`
   * - ``toolchains``
     - list of strings
     - :option:`corefarm-helper --toolchain`, one GCC driver per entry; ``~``
       is the home directory
   * - ``toolchain_dirs``
     - list of strings
     - :option:`corefarm-helper --toolchain-dir`, one directory per entry
   * - ``auto_update``
     - boolean
     - Install newer builds the coordinator offers and restart when idle.
       Default: ``true``. See :doc:`../updates`.
   * - ``update_version``
     - string
     - Only run this version, if the coordinator has it (pin or roll back).
       See :ref:`pinning-updates`.

``[cache]``
~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 18 22 60

   * - Key
     - Type
     - Same as
   * - ``enabled``
     - boolean
     - :envvar:`COREFARM_CACHE`. Default: ``false``.
   * - ``dir``
     - path
     - :envvar:`COREFARM_CACHE_DIR`
   * - ``size_mb``
     - integer (MB)
     - :envvar:`COREFARM_CACHE_SIZE`. Default: 5120.
   * - ``remote``
     - string
     - :envvar:`COREFARM_CACHE_REMOTE`: the :ref:`shared cache server
       <shared-cache>`, ``http(s)://host:port``. Setting it enables the
       cache unless ``enabled = false``.
   * - ``remote_token``
     - string
     - :envvar:`COREFARM_CACHE_TOKEN`. Keep the file private
       (``chmod 600``) when it holds a token.
   * - ``remote_read_only``
     - boolean
     - :envvar:`COREFARM_CACHE_REMOTE_READ_ONLY`. Default: ``false``.
   * - ``remote_ca``
     - path
     - :envvar:`COREFARM_CACHE_REMOTE_CA`. Default: ``ca.pem`` in the
       ``[daemon] tls`` directory.
   * - ``base_dir``
     - string or list of paths
     - :envvar:`COREFARM_CACHE_BASEDIR`: checkouts and SDKs whose absolute
       location shouldn't matter for hits (``["~/ws", "~/sdk-1.0"]``), see
       :ref:`base-dir`. Default: none.

``[coordinator]``
~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 18 22 60

   * - Key
     - Type
     - Same as
   * - ``listen``
     - string
     - :option:`corefarm-coordinator --listen`
   * - ``ui``
     - string
     - :option:`corefarm-coordinator --ui`
   * - ``advertise``
     - string
     - :option:`corefarm-coordinator --advertise`
   * - ``tls``
     - path
     - :option:`corefarm-coordinator --tls`
   * - ``revoked``
     - path
     - :option:`corefarm-coordinator --revoked`
   * - ``state``
     - path
     - :option:`corefarm-coordinator --state`
   * - ``users``
     - path
     - :option:`corefarm-coordinator --users`
   * - ``history_jobs``
     - integer
     - Jobs kept in the build history, in memory and per history file. Default:
       50000. See :ref:`history`.
   * - ``scale_up``
     - string
     - :option:`corefarm-coordinator --scale-up`
   * - ``scale_down``
     - string
     - :option:`corefarm-coordinator --scale-down`
   * - ``scale_up_after_secs``
     - integer (seconds)
     - How long demand must exceed the offered slots before ``scale_up``
       runs. Default: 60.
   * - ``scale_down_idle_mins``
     - integer (minutes)
     - How long a helper must be idle before ``scale_down`` runs for it.
       Default: 15.
   * - ``scale_interval_secs``
     - integer (seconds)
     - Least time between the starts of two scale commands. Default: 120.
   * - ``update_dir``
     - path
     - :option:`corefarm-coordinator --update-dir`
   * - ``update_pin``
     - string
     - Offer this version to all helpers and initiators, even when newer ones
       are in ``update_dir`` (roll back). See :ref:`pinning-updates`.
   * - ``web_upgrade``
     - boolean
     - Admins may upgrade in the web UI. Default: true. See :ref:`Upgrade in the web
       UI <web-upgrade>`.
   * - ``release_check``
     - boolean
     - Ask GitHub every hour for a new release, and show a note in the web UI.
       Default: true. See :ref:`web-upgrade`.

Examples
--------

A developer's ``~/.config/corefarm/config.toml``, so that ``corefarmd`` needs
no options and every build uses the result cache:

.. code-block:: toml

   [daemon]
   coordinator = "coord.example.com:7690"
   tls = "/home/alice/.config/corefarm/tls"

   [cache]
   enabled = true
   remote = "https://coord.example.com:7710"
   remote_token = "<read token>"
   remote_read_only = true

A workstation's ``/etc/corefarm/config.toml``, donating four cores outside
office hours:

.. code-block:: toml

   [helper]
   listen = "0.0.0.0:7700"
   slots = 4
   workdir = "/var/lib/corefarm"
   tls = "/etc/corefarm/tls"
   coordinator = "coord.example.com:7690"
   schedule = ["18:00-08:00"]
   max_load = 0.5
