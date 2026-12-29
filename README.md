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
- **One place to steer the farm.** An optional [coordinator](#coordinator-and-web-ui)
  finds helpers for you, shows builds in a web UI, and lets you change donated
  cores, schedules and limits at runtime.
- **Result cache.** Identical compiles are answered from a local [cache](#result-cache)
  with ccache-style keys, optionally backed by a shared cache server that CI fills.
- **More than compiles.** Allowed tools (code generators, shader compilers) run on
  helpers too, and [task files](#task-files) distribute work without a build
  system, such as shader batches or test shards.
- **Small.** Four self-contained binaries of a few MB each; the Linux builds are fully static.

> [!NOTE]
> corefarm is a preview (milestone **M8**). Exec mode, interception and the
> sandbox are Linux only; macOS and Windows use compile mode. Expect rough
> edges, and see the [roadmap](#roadmap) for what's next.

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

## Contents

- [Quick start](#quick-start)
- [How it works](#how-it-works)
- [Install](#install)
- [Manual setup](#manual-setup)
- [Usage](#usage)
- [Result cache](#result-cache)
- [Task files](#task-files)
- [Coordinator and web UI](#coordinator-and-web-ui)
- [Configuration file](#configuration-file)
- [Cross-platform](#cross-platform)
- [Security](#security)
- [Development](#development)
- [Roadmap](#roadmap)
- [Comparison](#comparison)

## How it works

A job runs in one of two modes. `corefarmd` picks the best one each helper supports.

**Exec mode** (Linux initiator and helper, M1). The helper runs your original
command, unchanged, inside a sandbox. The sandbox's root file system is your
machine's, served on demand over the connection:

```
 initiator (your machine)                       helper
┌──────────────────────────────────────┐       ┌───────────────────────────────────────┐
│ corefarm run -- make -j64            │       │ corefarm-helper                       │
│  └─ gcc -c a.c -o a.o  (intercepted) │       │  └─ sandbox: user + mount namespace   │
│       │ 1. ask for a slot            │       │      /      overlayfs                 │
│       ▼                              │       │       ├─ upper: tmpfs (job's writes)  │
│     corefarmd ── 2. job: argv, env, ─┼──────▶│       └─ lower: FUSE view of the      │
│       │          cwd                 │       │          initiator's files            │
│       │                              │       │      3. gcc -c a.c -o a.o             │
│       │◀─ 4. stat/readdir/read ──────┼───────┼─ (misses only; content cache by      │
│       │   (exported paths only)      │       │     BLAKE3 hash)                      │
│     5. apply written files ◀─────────┼───────┼─ changed files, exit code, output    │
└──────────────────────────────────────┘       └───────────────────────────────────────┘
```

The helper needs no compiler, headers or libraries: it runs yours. Each file is
transferred once per helper and then served from its content cache, so the
second build ships only your changed sources.

**Compile mode** (any OS, M0). The initiator preprocesses (`gcc -E`), the
helper compiles the preprocessed source with its own compiler and returns the
object file. Used for macOS and Windows, mixed-OS pools, and helpers without
sandbox support.

| Binary | Runs on | Role |
|---|---|---|
| `corefarm` | initiator | Compiler wrapper (`corefarm gcc ...`) and interceptor (`corefarm run -- make`). |
| `corefarmd` | initiator | Scheduler daemon. Hands out local slots first, then helper slots. Serves files to sandboxed jobs, checks their results, handles failures. |
| `corefarm-helper` | helper | Runs jobs: sandboxed (exec mode) or as plain compiles in a scratch directory (compile mode). |
| `corefarm-coordinator` | any one machine (optional) | Knows all helpers and tells initiators which ones to use. Web UI with runtime settings and a build monitor. Jobs don't pass through it. |

Compiler output (warnings, errors) appears exactly as it would locally, with
your original file names and line numbers. Exit codes are passed through
unchanged. In exec mode the object files are byte-identical to a local build.

## Install

### Prebuilt binaries

To set up a farm, download `corefarm-<version>-all-systems.tar.gz` from the
[releases page](https://github.com/thorsten-klein/corefarm/releases). There is no
release yet; until then take it from the newest green run of the
[Build workflow](https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml?query=branch%3Adevelop)
(needs a GitHub login). It has the packages for all systems and the documentation. Unpack it on the coordinator's machine and run
`./setup.sh` (Linux) or `setup.cmd` (Windows). It asks for what it needs,
creates the certificates and starts the services. For all other machines, open
the coordinator's web UI, click *Add a machine* and copy the command.

To upgrade a machine later, run `/opt/corefarm/corefarm upgrade corefarm-<version>-all-systems.tar.gz`.

There is also an archive for each system:

| Platform | Archive |
|---|---|
| Linux x86_64 (static) | `corefarm-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux aarch64 (static) | `corefarm-<version>-aarch64-unknown-linux-musl.tar.gz` |
| Windows x86_64 | `corefarm-<version>-x86_64-pc-windows-msvc.zip` |

Each archive contains all four binaries. The setup script puts them into
`/opt/corefarm` (Windows: `C:\Program Files\corefarm`). The commands here use that path.
`corefarm-coordinator` is only needed on one machine, and only if you use a
coordinator. On macOS, build from source.

Releases also contain `.deb` and `.rpm` packages for both Linux
architectures (binaries, systemd units, example `/etc/corefarm/config.toml`;
no service is started), and an `install.sh` that downloads and verifies the
archive for your machine. The Windows archive has `install-service.ps1`
to run helpers as Windows services. After the first release, this works:

```sh
curl -fsSL https://github.com/thorsten-klein/corefarm/releases/latest/download/install.sh | sh
```

See the [installation guide](https://thorsten-klein.github.io/corefarm/installation.html).

### From source

```sh
git clone https://github.com/thorsten-klein/corefarm.git
cd corefarm
cargo build --release      # Rust 1.85+
# binaries in target/release/
```

## Manual setup

`corefarm init` writes the config file for you; this is the same setup with
command line options only.

**1. Start a helper** on each machine that should donate cores:

```sh
/opt/corefarm/corefarm-helper --listen 0.0.0.0:7700 --slots 16
```

On Linux, the helper runs jobs in a sandbox and needs nothing else installed
(see [Sandbox requirements](#sandbox-requirements)). For compile mode (macOS,
Windows, mixed OSes) helpers need the same compiler as the initiator, or clang
(see [Cross-platform](#cross-platform)).

**2. Start the daemon** on your machine:

```sh
/opt/corefarm/corefarmd --local-slots 8 \
          --helper buildbox1:7700=16 \
          --helper buildbox2:7700=16 &
```

(With a [coordinator](#coordinator-and-web-ui), `--coordinator coord:7690`
replaces the `--helper` list.)

**3. Build** with a parallelism level that matches all slots combined:

```sh
/opt/corefarm/corefarm run -- make -j40                         # Linux
make -j40 CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"    # any OS
```

`corefarmd` logs one line per job, so you can watch where work goes:

```
[corefarmd] local src/main.c 212ms
[corefarmd] remote buildbox1:7700 exec src/parser.c 340ms (served 12 KiB)
[corefarmd] remote buildbox2:7700 exec src/lexer.c 298ms (served 9 KiB)
```

For anything beyond a trusted lab network, turn on [mutual TLS](#security).

## Usage

### Build systems

Check a build before the first real run: `corefarm doctor -- <build command>`
shows for its first compile jobs whether the compiler was recognized, which mode
they would run in and which files a sandboxed job could not read.

| Build system | How |
|---|---|
| anything (Linux) | `/opt/corefarm/corefarm run -- <build command>` |
| make | `make -jN CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"` |
| CMake | `cmake -DCMAKE_C_COMPILER_LAUNCHER=/opt/corefarm/corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=/opt/corefarm/corefarm ..` |
| Ninja (via CMake) | as above, then `ninja -jN` |
| Autotools | `./configure CC="/opt/corefarm/corefarm gcc" CXX="/opt/corefarm/corefarm g++"` |

### `corefarm run` (Linux)

```sh
/opt/corefarm/corefarm run [--intercept PROG,...] [--exec PROG,...] [--export DIR] -- <command> [args...]
```

Starts the build with a small `LD_PRELOAD` library (embedded in the
`corefarm` binary) that redirects every `exec` of a compiler anywhere in the
build's process tree through `corefarm`. No `CC=`, no build file changes, and
it also catches compilers called from scripts and nested builds.

- `--intercept` replaces the list of intercepted programs (default:
  `@compilers`, every `cc`, `c++`, `gcc`, `g++`, `clang`, `clang++`, also with
  a target prefix or version suffix such as `arm-none-eabi-gcc` or `gcc-13`,
  wherever it is installed).
- `--export DIR` lets remote jobs of this build read `DIR` (same as
  `COREFARM_EXPORT`).
- With helpers available, `MAKEFLAGS=-jN` and `CMAKE_BUILD_PARALLEL_LEVEL=N`
  (local plus helper slots) are set unless already set. The summary hints at
  a better `-j` when helpers stayed idle.
- `--exec` adds non-compiler programs that may run remotely in the sandbox,
  such as code generators. Only list deterministic tools that read and write
  files and do nothing else.

Statically linked build tools (rare) bypass `LD_PRELOAD`; use the wrapper for those.

### What gets distributed

Single-source compiles (`-c`, `-S`) of C and C++ with gcc or clang, plus
programs listed with `--exec` / `COREFARM_EXEC` (exec mode only).

In exec mode, a job runs remotely only if everything it touches is exported
(see [Security](#security)) and everything it writes is inside the project.
Otherwise the remote result is discarded and the job runs locally, with the
reason in `corefarmd`'s log.

In compile mode these run locally:

- linking and anything without `-c`
- `-E`, `-S`, `-M`, `-MM`, `-fsyntax-only`
- `-x <lang>`, response files (`@file`), `-save-temps`
- host-dependent flags such as `-march=native`

Dependency files from `-MD` and `-MMD` are written either way, so
incremental builds keep working.

### `corefarmd` options

| Option | Default | Meaning |
|---|---|---|
| `--socket ENDPOINT` | see below | Where `corefarm` connects |
| `--local-slots N` | CPU count | Jobs run locally before helpers are used. `0` sends everything remote. |
| `--helper ADDR[=SLOTS]` | slots: 4 | Helper address and slot count. Repeatable. |
| `--export DIR` | | Let sandboxed jobs read `DIR` too. Repeatable. The compiler's own installation is exported automatically (`auto_export_toolchain`). |
| `--tls DIR` | | Mutual TLS with `DIR/ca.pem`, `DIR/initiator.pem`, `DIR/initiator.key` |
| `--timeout SECS` | 300 | Max time of one remote attempt before falling back (late jobs also run locally earlier, see `--straggler-secs`) |
| `--coordinator ADDR` | | Get helpers from a coordinator (`host:port`) and report jobs to it. Several (comma-separated or repeated) are tried in order. |
| `--pool NAME` | `default` | Use only the coordinator's helpers of this pool |
| `--priority N` | 1 | Weight in the coordinator's fair share of helper slots |
| `--config FILE` | | Config file to read instead of the default one |

`corefarmd gen-certs DIR` (same as `corefarm certs init DIR`) creates a farm CA
plus helper and initiator certificates.

A helper that fails is skipped for 30 seconds. If no local slots are configured
and no helper is reachable, jobs run locally anyway instead of waiting.

### `corefarm-helper` options

| Option | Default | Meaning |
|---|---|---|
| `--listen ADDR` | `127.0.0.1:7700` | TCP address. Loopback by default, see [Security](#security). |
| `--slots N` | CPU count | Concurrent jobs |
| `--workdir DIR` | `$TMPDIR/corefarm-helper` | Scratch space and content cache |
| `--cache-size MB` | 10240 | Content cache limit; least recently used files are evicted |
| `--tls DIR` | | Require mutual TLS with `DIR/ca.pem`, `DIR/helper.pem`, `DIR/helper.key` |
| `--timeout SECS` | 600 | Max run time of one job |
| `--no-sandbox` | | Accept only compile-mode jobs |
| `--coordinator ADDR` | | Register with a coordinator (`host:port`) and follow its settings. Several are tried in order. |
| `--pool NAME` | `default` | Pool this helper belongs to |
| `--name NAME` | host name | Name shown in the coordinator |
| `--advertise ADDR` | as seen by the coordinator | Address initiators should use to reach this helper |
| `--schedule HH:MM-HH:MM` | always | Only take jobs in this daily window (local time). Repeatable; `18:00-08:00` wraps around midnight. |
| `--max-load X` | | Pause while the machine's load per CPU, not counting own jobs, is above `X` |
| `--control PATH` | `control.sock` in `--workdir` | Local endpoint for `status`, `pause`, `resume` |
| `--config FILE` | | Config file to read instead of the default one |

A paused helper (outside its schedule, too busy, disabled in the coordinator,
paused locally) finishes running jobs and rejects new ones; initiators run
those locally and skip the helper for 30 seconds.

On the helper machine itself, `corefarm-helper status` shows slots, running
jobs and the coordinator connection, and `corefarm-helper pause --for 2h` /
`resume` take the cores back for a while. On Windows, `corefarm-helper
service install` runs the helper as a service.

#### Sandbox requirements

Exec mode needs a Linux helper with unprivileged user namespaces, `/dev/fuse`
and overlayfs (kernel 5.11+). The helper checks this at startup and prints
`sandbox: yes` or the reason it is disabled. It refuses to run sandboxes as
root. On Ubuntu 23.10+, AppArmor blocks unprivileged user namespaces by default:

```sh
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
```

### Environment

| Variable | Used by | Meaning |
|---|---|---|
| `COREFARM_SOCKET` | `corefarm`, `corefarmd` | Daemon endpoint. Unix: socket path, default `$XDG_RUNTIME_DIR/corefarm.sock` or `/tmp/corefarm-<uid>.sock`. Windows: loopback `host:port`, default `127.0.0.1:7799`. |
| `COREFARM_VERBOSE` | `corefarm` | Print why a job fell back to local |
| `COREFARM_AUTOSTART` | `corefarm` | `0`: don't start `corefarmd` in the background when it isn't running (also `[daemon] autostart = false`) |
| `COREFARM_EXEC` | `corefarm` | Extra programs (`:` or `,` separated) that may run in the sandbox; set by `corefarm run --exec` |
| `COREFARM_NO_EXEC` | `corefarm` | Never use exec mode, only compile mode |
| `COREFARM_CACHE` | `corefarm` | `1`: use the [result cache](#result-cache); `0`: don't, even if the config file enables it |
| `COREFARM_CACHE_DIR` | `corefarm` | Result cache directory (default `~/.cache/corefarm/results`) |
| `COREFARM_CACHE_SIZE` | `corefarm` | Result cache size limit in MB (default 5120) |
| `COREFARM_CACHE_REMOTE` | `corefarm` | Shared cache server, `http(s)://host:port` |
| `COREFARM_CACHE_TOKEN` | `corefarm` | Bearer token for the shared cache |
| `COREFARM_CACHE_REMOTE_READ_ONLY` | `corefarm` | `1`: download from the shared cache, never upload |
| `COREFARM_CACHE_REMOTE_CA` | `corefarm` | CA certificate of an `https` shared cache (default: `ca.pem` in `[daemon] tls`) |
| `COREFARM_CACHE_BASEDIR` | `corefarm` | Checkout/SDK directories whose location doesn't matter for cache hits (`:`-separated), like ccache's `base_dir` |
| `COREFARM_CONFIG` | all | Config file to read instead of the user's or the system's |
| `COREFARM_CONFIGS` | all | Additional config files (`:`-separated), merged with that file: lists add up, for other settings the first file wins |
| `COREFARM_FS_TRACE` | `corefarm-helper` | File to log every file request of sandboxed jobs to, for debugging |

## Result cache

Off by default. Turn it on with `COREFARM_CACHE=1` or `[cache] enabled = true`
in the config file:

```sh
COREFARM_CACHE=1 /opt/corefarm/corefarm run -- make -j64
/opt/corefarm/corefarm cache stats          # directory, entries, size
/opt/corefarm/corefarm cache clear
```

Successful `-c` compiles are stored (object file, warnings) under a key in the
style of ccache's preprocessor mode: the compiler's identity (hash of its
binary and `--version` output), the language, the non-preprocessor options,
the working directory when debug info records it, and the preprocessed
source. File accesses observed through interception never feed the key:
interception only routes jobs, it never decides what is cached. A hit is
answered on the initiator without asking for a slot, with or without
`corefarmd`. Options whose output can't be reproduced from the key
(`--coverage`, `-fprofile-*`, `-gsplit-dwarf`, `-frecord-*`, `-ftime-trace`,
...) are never cached.

A team can share results through `corefarm cache serve`, a small HTTP(S)
server with separate read and write tokens: CI uploads, developers download.

```sh
/opt/corefarm/corefarm cache serve --listen 0.0.0.0:7710 --dir /var/lib/corefarm/cache \
    --read-token-file read.tokens --write-token-file write.tokens --tls /etc/corefarm/tls
# CI:         COREFARM_CACHE_REMOTE=https://cache:7710 COREFARM_CACHE_TOKEN=<write token>
# developers: [cache] remote = "https://cache:7710", remote_token = "<read token>", remote_read_only = true
```

Order: local cache, then the shared cache (hits are kept locally), then the
compile, whose result is uploaded unless read-only. Any shared-cache problem
is a miss and never breaks the build. See the
[cache documentation](https://thorsten-klein.github.io/corefarm/cache.html).

## Task files

`corefarm tasks FILE [-j N] [--keep-going]` runs commands described in a TOML
file in dependency order and in parallel, each through `corefarmd`: on a helper
in exec mode when allowed (`remote = true`, the default), locally otherwise.

```toml
[[task]]
id = "blur.frag"
command = ["glslc", "-O", "shaders/blur.frag", "-o", "out/blur.spv"]

[[task]]
id = "pack"
command = ["python3", "pack.py", "out/"]
after = ["blur.frag"]
remote = false
```

Programs besides compilers that intercepted builds may send to helpers are
listed in `[daemon] remote_tools = ["protoc", "glslc"]` (or `corefarm run
--exec`); everything else runs locally. See the
[task file documentation](https://thorsten-klein.github.io/corefarm/tasks.html).

## Coordinator and web UI

Optional. Instead of giving every initiator a list of helpers, run one
coordinator per farm:

```sh
/opt/corefarm/corefarm-coordinator --tls /etc/corefarm/tls                           # helpers and initiators: port 7690
/opt/corefarm/corefarm-helper --listen 0.0.0.0:7700 --tls DIR --coordinator coord:7690 --schedule 18:00-08:00
/opt/corefarm/corefarmd --tls DIR --coordinator coord:7690
```

Helpers register themselves; initiators get the usable helpers of their pool
every two seconds, share them fairly by priority with other initiators that
build at the same time, and report finished jobs. Builds started with
`corefarm run` are labeled with their project, directory and command. The web UI
(`http://127.0.0.1:7680/`, loopback only by default; use an SSH tunnel, or
`--users FILE` for a login with admin and viewer roles) shows helpers,
initiators, builds with a live per-slot timeline, farm utilization, time
saved and an audit log, and lets you enable or disable helpers, change their
donated slots and pools, set initiator priorities, cap the helper slots per
initiator and keep busy or low-memory helpers out of the pool. Optional
`scale_up`/`scale_down` commands add cloud helpers when builds queue up.
History is kept on disk and exported as CSV. The same actions are available
as a JSON API:

```sh
curl -s http://127.0.0.1:7680/api/state
curl -s -X POST -H 'X-Corefarm: 1' -d '{"slots": 2}' http://127.0.0.1:7680/api/helpers/ws-bob
```

Settings survive restarts (`--state`, default
`~/.local/state/corefarm/coordinator.json`). See the
[coordinator documentation](https://thorsten-klein.github.io/corefarm/configuration/corefarm-coordinator.html).

## Configuration file

Optional. One TOML file with a section per program, read from
`$COREFARM_CONFIG`, `~/.config/corefarm/config.toml` or
`/etc/corefarm/config.toml` (first one found). `$COREFARM_CONFIGS` adds more
files, for example one in the repository of a project. Command line options override
it; unknown keys are errors.

```toml
[daemon]
coordinator = "coord:7690"
tls = "/home/me/.config/corefarm/tls"

[helper]
listen = "0.0.0.0:7700"
slots = 4
coordinator = "coord:7690"
schedule = ["18:00-08:00"]
max_load = 0.5

[cache]
enabled = true

[coordinator]
ui = "127.0.0.1:7680"
```

See the [configuration file reference](https://thorsten-klein.github.io/corefarm/configuration/config-file.html).

## Cross-platform

Initiators and helpers on Linux, macOS and Windows work together in any combination.

**One wire format.** Messages are length-prefixed bincode with fixed-width
little-endian integers. A golden-bytes test pins the format, and CI runs it
on every platform.

**Target-aware helpers.** Each job carries the target triple of the
initiator's compiler (`-dumpmachine`). The helper decides:

| Helper's compiler | Job target | Result |
|---|---|---|
| any | same as the helper's | compiled as-is |
| clang, and the initiator uses clang | different | compiled with `--target=<triple>` |
| gcc | different | rejected, compiled locally on the initiator |

Cross-compiling needs no target headers or SDK, because the source arrives
already preprocessed. So a Linux box running clang can build objects for
macOS (Mach-O) and Windows (COFF) initiators. CI checks this on every
platform.

On Windows, clang, MinGW gcc and MSVC (`cl.exe` and `clang-cl`, compiled by
helpers with `clang-cl` or the same `cl.exe`) are supported; see the
[Visual Studio guide](https://thorsten-klein.github.io/corefarm/examples/visual-studio.html).

## Security

> [!WARNING]
> Without `--tls`, anyone who can reach a helper's port can submit jobs, and
> anyone on the network path can read and change traffic. Use `--tls` on any
> network you don't fully trust. Helpers are trusted to return correct
> results: a malicious helper can return malicious object files.

**Mutual TLS.** Create certificates once and copy them to each machine:

```sh
/opt/corefarm/corefarm certs init ~/corefarm-ca             # ca.pem/.key, helper.pem/.key, initiator.pem/.key
/opt/corefarm/corefarm-helper --listen 0.0.0.0:7700 --tls DIR # needs ca.pem, helper.pem, helper.key
/opt/corefarm/corefarmd --helper buildbox1:7700 --tls DIR     # needs ca.pem, initiator.pem, initiator.key
```

One certificate per person or CI runner, join bundles and revocation:

```sh
/opt/corefarm/corefarm certs issue --ca ~/corefarm-ca --role initiator --name ci   # -> ~/corefarm-ca/ci/
/opt/corefarm/corefarm certs bundle --ca ~/corefarm-ca --name alice --coordinator coord:7690   # alice.tar
/opt/corefarm/corefarm certs list ~/corefarm-ca
/opt/corefarm/corefarm certs revoke --ca ~/corefarm-ca alice   # then copy revoked.txt to helpers/coordinator
```

Both sides verify the other against the farm CA. Keep `ca.key` off the
helpers; it's only needed to issue more certificates. A coordinator uses the
helper files (`corefarm-coordinator --tls DIR`). Certificates created before
M4 must be regenerated: helpers now also connect to the coordinator as TLS
clients, which older helper certificates don't allow.

**Coordinator.** Without `--tls`, anyone who can reach its port can register
a helper or read the helper list. Its web UI and JSON API have no login and
listen on loopback by default; `POST` requests must carry the header
`X-Corefarm: 1`, so other web sites can't change settings through your
browser.

**What a sandboxed job can read.** `corefarmd` serves only:
- system directories (`/usr`, `/bin`, `/lib*`, `/opt`, `/etc/alternatives`, `/etc/ld.so.*`, `/nix/store`),
- the project: the nearest directory above the job's working directory with a
  `.corefarm-root` file, else a directory holding several git repositories
  side by side (a multi-repository workspace), else the nearest one with `.git`
  (see the docs, "The project"),
- the installation of the compiler the job runs (prefix and sysroot; only
  directories owned by you or root, never your home directory itself),
- directories given with `--export`, `[daemon] exports` (`~` and `$VAR` are
  expanded) or `COREFARM_EXPORT`.

Everything else, such as the rest of your home directory, `~/.ssh` or
`/etc/shadow`, is never sent. If a job touches an existing file there, its
remote result is discarded and it runs locally. Looking up names that don't
exist (`$PATH` or include path searches) is harmless.

**What a sandboxed job can write.** Only files inside the project are applied
on the initiator. Writes elsewhere make the job run locally instead.

**Environment.** Variables that look like secrets (names containing `TOKEN`,
`SECRET`, `PASSWORD`, `CREDENTIAL`, `API_KEY`, `PRIVATE`, plus `SSH_AUTH_SOCK`,
`LD_PRELOAD` and `COREFARM_*`) are not sent with jobs.

**On the helper.** Each job runs as the helper's user in a new user and mount
namespace with `no_new_privs`, its own `/tmp`, a read-only view of the
initiator's files and a throwaway overlay for writes, and in its own network
namespace with only loopback, unless both the initiator and the helper allow
network access (`--allow-network`). Compile-mode jobs only run known compiler names and refuse
plugin, spec, wrapper and output-path flags.

**Locally.** `corefarm-helper` listens on loopback unless told otherwise and
warns when bound elsewhere without TLS. On Unix, the daemon socket is created
with mode `0600`. On Windows, the daemon only binds loopback, but any local
user can connect to it.

## Development

```sh
cargo test                                      # unit tests
python3 -m pytest tests/integration             # integration tests (Linux/macOS, needs make + gcc)
python3 tests/smoke.py --bin target/release     # minimal smoke test (any OS, incl. Windows)
sphinx-build -W -b html doc doc/_build/html     # documentation (pip install -r doc/requirements.txt)
```

The integration tests start real helpers and daemons on this machine and build
a sample C/C++ project through them. They cover compile mode, exec mode
(byte-identical objects, project under `/tmp` and under `$HOME`, cache reuse
on the second build), interception with `corefarm run`, export and output
policies, secret filtering, mutual TLS, fallbacks, scheduling, the result
cache and the coordinator. Set
`COREFARM_BIN=target/release` to skip the build step. Sandbox tests are
skipped where user namespaces or FUSE are unavailable, unless
`COREFARM_REQUIRE_SANDBOX=1` is set (as in CI).

```
crates/
  proto/             wire protocol, TLS, transport, config file, shared helpers
  corefarm/          wrapper (args.rs: what can be distributed), result cache (cache.rs), `run` and the LD_PRELOAD shim
  corefarmd/         initiator daemon: scheduler (sched.rs), export policy (exports.rs)
  corefarm-helper/   helper: content cache (cas.rs), sandbox (sandbox.rs), FUSE view (vfs.rs), schedules (control.rs)
  coordinator/       corefarm-coordinator: farm state (state.rs), web UI and JSON API (http.rs, ui.html)
tests/
  integration/       pytest suite
  smoke.py           portable smoke test
  e2e/sample/        sample C/C++ project used by the tests
doc/                 Sphinx documentation (GitHub Pages)
.github/workflows/
  ci.yml             fmt, clippy, unit, smoke and integration tests on Linux, Windows
  build.yml          release archives for 3 targets, GitHub release on v* tags
  docs.yml           Sphinx docs, published to the gh-pages branch from develop
```

## Roadmap

| Milestone | Scope | |
|---|---|---|
| **M0** | Preprocess locally, compile remotely, local-first scheduling, per-job fallback, cross-platform | ✅ |
| **M1** | Exec mode: helpers see the initiator's file tree through a FUSE view and an overlayfs sandbox. No toolchain needed on helpers. | ✅ |
| **M2** | Content-addressed cache on helpers, metadata cache, mutual TLS, compression | ✅ |
| **M3** | Process interception (`LD_PRELOAD`): any build system, no `CC=` needed, non-compiler tools | ✅ |
| **M4** | Config file, coordinator with web UI (helper discovery, build monitor, adjustable donated cores, schedules, limits per initiator, load-aware helper selection), result cache with ccache-style keys (compiler + command line + preprocessed source) | ✅ |
| **M5** | Build monitor timeline, persistent history and statistics, CSV export, build summary after `corefarm run` | ✅ |
| **M6** | Shared result cache server, task files (shaders, assets, test shards), allow list of remote tools | ✅ |
| **M7** | MSVC: `cl.exe` / `clang-cl` jobs, `/Zi` → `/Z7`, helper toolchains, MSBuild and CMake integration (not yet verified with Visual Studio itself) | ✅ |
| **M8** | Pools, priorities and fair share; coordinator login, roles and audit log; autoscale hooks; coordinator failover; sandbox network isolation; block-wise transfer; packages, install script, Windows services, helper status/pause/resume | ✅ |

Known limitations:
- Exec mode is Linux to Linux on the same CPU architecture. Other combinations use compile mode.
- In compile mode, helpers need the same compiler version as the initiator, and preprocessing uses initiator CPU.
- MSVC precompiled headers are never used remotely; the `cl.exe` path isn't verified with Visual Studio itself yet.
- Coordinator failover has no state replication; login sessions are in memory; the UI is plain HTTP (use a reverse proxy for HTTPS).
- No tray icon, no MSI, no macOS release archives yet.

See the [roadmap](https://thorsten-klein.github.io/corefarm/roadmap.html) for the full list.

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
