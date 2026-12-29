<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.svg">
    <img src="docs/logo.svg" alt="corefarm: distributed builds on idle cores" width="520">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml/badge.svg" alt="Build"></a>
  <a href="https://thorsten-klein.github.io/corefarm/"><img src="https://img.shields.io/badge/docs-gh--pages-2ea043" alt="Documentation"></a>
  <img src="https://img.shields.io/badge/platforms-linux%20%7C%20macOS%20%7C%20windows-2ea043" alt="Platforms: Linux, macOS, Windows">
  <img src="https://img.shields.io/badge/status-M8%20preview-d29922" alt="Status: M8 preview">
</p>

<p align="center">
  <b>Turn the idle CPU cores on your network into one big build machine.</b><br>
  Keep your build system. Run <code>corefarm run -- make -j64</code>.
</p>

---

corefarm spreads the compile jobs of your build across helper machines on
your network. Your build system stays the same: make, Ninja and CMake all
still decide what to build and in what order. corefarm only changes **where**
each compile runs.

```sh
/opt/corefarm/corefarm run -- make -j64                        # Linux: intercepts every compiler call
make -j64 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"   # any OS: explicit wrapper
```

- **Little to configure.** Tell it once where the helpers (or the coordinator)
  are with `corefarm init`; nothing to declare per project, nothing to keep in
  sync with your build. `corefarm doctor` checks the setup and prints the fix
  for anything that keeps jobs local.
- **Local first.** Your own cores fill up first; helpers take the overflow.
- **Never breaks your build.** Any failure (helper down, network gone, daemon not
  running) falls back to compiling that one job locally.
- **No toolchain on helpers (Linux).** Jobs run in a sandbox on the helper that
  sees your machine's compiler, headers and sources, fetched on demand and cached.
- **Cross-platform.** Linux, macOS and Windows binaries all speak the same protocol.
  Any helper with clang can compile for any initiator's target, MSVC (`cl.exe`)
  included, via `clang-cl` ([Visual Studio guide](https://thorsten-klein.github.io/corefarm/examples/visual-studio.html)).
- **One place to steer the farm.** An optional [coordinator](https://thorsten-klein.github.io/corefarm/configuration/corefarm-coordinator.html)
  finds helpers for you, shows builds in a web UI, and lets you change donated
  cores, schedules and limits at runtime.
- **Result cache.** Identical compiles are answered from a local [cache](https://thorsten-klein.github.io/corefarm/cache.html)
  with ccache-style keys, optionally backed by a shared cache server that CI fills.
- **More than compiles.** Allowed tools (code generators, shader compilers) run on
  helpers too, and [task files](https://thorsten-klein.github.io/corefarm/tasks.html) distribute work without a build
  system, such as shader batches or test shards.
- **Small.** Four self-contained binaries of a few MB each; the Linux builds are fully static.

> [!NOTE]
> corefarm is a preview (milestone **M8**). Exec mode, interception and the
> sandbox are Linux only; macOS and Windows use compile mode. Expect rough
> edges, and see the [roadmap](https://thorsten-klein.github.io/corefarm/roadmap.html) for what's next.

**Documentation: <https://thorsten-klein.github.io/corefarm/>**, with a
[getting started guide](https://thorsten-klein.github.io/corefarm/getting-started.html),
configuration reference and examples.

## Quick start

1. [Download](https://thorsten-klein.github.io/corefarm/installation.html#download)
   `corefarm-<version>-all-systems.tar.gz` to the machine that will be the
   coordinator. Unpack it and run `./setup.sh` (Windows: `setup.cmd`). Set a
   password for the web UI.
2. Open `http://HOST:7680/`, click *Add a machine* and run the shown command on
   each other machine. On Linux it looks like this:

   ```sh
   curl -fsS http://HOST:7680/install.sh | sh -s CODE
   ```

3. Build:

   ```sh
   /opt/corefarm/corefarm doctor                      # ✓/✗ for daemon, helpers, TLS, cache, each with its fix
   /opt/corefarm/corefarm doctor -- make -j32         # where would the first jobs go, which files aren't exported?
   /opt/corefarm/corefarm run -- make -j32            # Linux; any OS: make -j32 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"
   ```

`corefarmd` starts in the background when a build needs it (`corefarm init
--service` makes it a systemd user service instead). The build ends with a
summary: `[corefarm] build finished in 41.2 s: 412 jobs (380 remote, 32 local, ...)`
and, if jobs stayed local, the top reasons why. The
[getting started guide](https://thorsten-klein.github.io/corefarm/getting-started.html)
walks through it, also without a coordinator.

## How it works

A job runs in one of two modes. `corefarmd` picks the best one for each helper.

- **Exec mode** (Linux). The helper runs your original command in a sandbox. The
  sandbox sees your machine's files, sent on demand and cached. The helper needs no
  compiler, headers or libraries.
- **Compile mode** (any OS). Your machine preprocesses the source. The helper
  compiles it with its own compiler and returns the object file.

| Binary | Runs on | Role |
|---|---|---|
| `corefarm` | initiator | Compiler wrapper (`corefarm gcc ...`) and interceptor (`corefarm run -- make`). |
| `corefarmd` | initiator | Scheduler daemon. Hands out local slots first, then helper slots. Serves files to sandboxed jobs, checks their results, handles failures. |
| `corefarm-helper` | helper | Runs jobs: sandboxed (exec mode) or as plain compiles in a scratch directory (compile mode). |
| `corefarm-coordinator` | any one machine (optional) | Knows all helpers and tells initiators which ones to use. Web UI with runtime settings and a build monitor. Jobs don't pass through it. |

[Concepts](https://thorsten-klein.github.io/corefarm/concepts.html) explains the details.

## Documentation

| Topic | Page |
|---|---|
| Download, setup, add a machine, upgrade | [Installation](https://thorsten-klein.github.io/corefarm/installation.html) |
| make, CMake, Ninja, Meson and others | [Build systems](https://thorsten-klein.github.io/corefarm/examples/build-systems.html) |
| Options, config file, environment | [`corefarm`](https://thorsten-klein.github.io/corefarm/configuration/corefarm.html), [config file](https://thorsten-klein.github.io/corefarm/configuration/config-file.html), [environment](https://thorsten-klein.github.io/corefarm/configuration/environment.html) |
| Web UI, pools, schedules, logins | [Coordinator](https://thorsten-klein.github.io/corefarm/configuration/corefarm-coordinator.html) |
| Local and shared result cache | [Result cache](https://thorsten-klein.github.io/corefarm/cache.html) |
| Certificates, sandbox, what a job can read | [Security](https://thorsten-klein.github.io/corefarm/security.html) |
| Linux, macOS and Windows together | [Mixed OS](https://thorsten-klein.github.io/corefarm/examples/mixed-os.html) |
| CI | [CI](https://thorsten-klein.github.io/corefarm/examples/ci.html) |
| Something doesn't work | [Troubleshooting](https://thorsten-klein.github.io/corefarm/troubleshooting.html) |
| Build from source, tests, code layout | [Development](https://thorsten-klein.github.io/corefarm/development.html) |
| Milestones and known limitations | [Roadmap](https://thorsten-klein.github.io/corefarm/roadmap.html) |

## Comparison

| | corefarm | distcc | icecream | sccache |
|---|---|---|---|---|
| Distributes compiles | ✅ | ✅ | ✅ | ✅ (dist mode) |
| Local-first scheduling | ✅ | partial (`localhost` in host list) | ✅ | ❌ |
| Per-job local fallback | ✅ | ✅ | ✅ | ✅ |
| Windows initiators | ✅ | ❌ | ❌ | partial |
| Mixed-OS pools via clang | ✅ | ❌ | partial | ❌ |
| Toolchain-free helpers | ✅ (Linux, lazy file system) | ❌ | ships toolchain tarballs | ships toolchain tarballs |
| No build changes (interception) | ✅ (Linux) | ❌ | ❌ | ❌ |
| Any process, not just compiles | ✅ (`--exec`) | ❌ | ❌ | ❌ |
| Mutual TLS | ✅ | ❌ (SSH mode) | ❌ | ✅ |
| Result caching | ✅ (local and shared server) | ❌ | ❌ | ✅ |

## License

Not chosen yet.
