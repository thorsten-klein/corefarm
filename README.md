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
  <img src="https://img.shields.io/badge/status-M3%20preview-d29922" alt="Status: M3 preview">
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
corefarm run -- make -j64                        # Linux: intercepts every compiler call
make -j64 CC="corefarm gcc" CXX="corefarm g++"   # any OS: explicit wrapper
```

- **No config files.** Nothing to declare, nothing to keep in sync with your build.
- **Local first.** Your own cores fill up first; helpers take the overflow.
- **Never breaks your build.** Any failure (helper down, network gone, daemon not
  running) falls back to compiling that one job locally.
- **No toolchain on helpers (Linux).** Jobs run in a sandbox on the helper that
  sees your machine's compiler, headers and sources, fetched on demand and cached.
- **Cross-platform.** Linux, macOS and Windows binaries all speak the same protocol.
  Any helper with clang can compile for any initiator's target.
- **Small.** Three self-contained binaries of a few MB each; the Linux builds are fully static.

> [!NOTE]
> corefarm is a preview (milestone **M3**). Exec mode, interception and the
> sandbox are Linux only; macOS and Windows use compile mode. Expect rough
> edges, and see the [roadmap](#roadmap) for what's next.

**Documentation: <https://thorsten-klein.github.io/corefarm/>**, with a
[getting started guide](https://thorsten-klein.github.io/corefarm/getting-started.html),
configuration reference and examples.

## Contents

- [How it works](#how-it-works)
- [Install](#install)
- [Quick start](#quick-start)
- [Usage](#usage)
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

Compiler output (warnings, errors) appears exactly as it would locally, with
your original file names and line numbers. Exit codes are passed through
unchanged. In exec mode the object files are byte-identical to a local build.

## Install

### Prebuilt binaries

Download the archive for your platform from the
[releases page](https://github.com/thorsten-klein/corefarm/releases):

| Platform | Archive |
|---|---|
| Linux x86_64 (static) | `corefarm-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux aarch64 (static) | `corefarm-<version>-aarch64-unknown-linux-musl.tar.gz` |
| Windows x86_64 | `corefarm-<version>-x86_64-pc-windows-msvc.zip` |

Each archive contains all three binaries. Put them on your `PATH`. On macOS,
build from source.

### From source

```sh
git clone https://github.com/thorsten-klein/corefarm.git
cd corefarm
cargo build --release      # Rust 1.85+
# binaries in target/release/
```

## Quick start

**1. Start a helper** on each machine that should donate cores:

```sh
corefarm-helper --listen 0.0.0.0:7700 --slots 16
```

On Linux, the helper runs jobs in a sandbox and needs nothing else installed
(see [Sandbox requirements](#sandbox-requirements)). For compile mode (macOS,
Windows, mixed OSes) helpers need the same compiler as the initiator, or clang
(see [Cross-platform](#cross-platform)).

**2. Start the daemon** on your machine:

```sh
corefarmd --local-slots 8 \
          --helper buildbox1:7700=16 \
          --helper buildbox2:7700=16 &
```

**3. Build** with a parallelism level that matches all slots combined:

```sh
corefarm run -- make -j40                         # Linux
make -j40 CC="corefarm gcc" CXX="corefarm g++"    # any OS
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

| Build system | How |
|---|---|
| anything (Linux) | `corefarm run -- <build command>` |
| make | `make -jN CC="corefarm gcc" CXX="corefarm g++"` |
| CMake | `cmake -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm ..` |
| Ninja (via CMake) | as above, then `ninja -jN` |
| Autotools | `./configure CC="corefarm gcc" CXX="corefarm g++"` |

### `corefarm run` (Linux)

```sh
corefarm run [--intercept PROG,...] [--exec PROG,...] -- <command> [args...]
```

Starts the build with a small `LD_PRELOAD` library (embedded in the
`corefarm` binary) that redirects every `exec` of a compiler anywhere in the
build's process tree through `corefarm`. No `CC=`, no build file changes, and
it also catches compilers called from scripts and nested builds.

- `--intercept` replaces the list of intercepted programs (default: `cc`,
  `c++`, `gcc`, `g++`, `clang`, `clang++` and versioned ones such as `gcc-13`
  found in `PATH`).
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
| `--export DIR` | | Let sandboxed jobs read `DIR` too. Repeatable. |
| `--tls DIR` | | Mutual TLS with `DIR/ca.pem`, `DIR/initiator.pem`, `DIR/initiator.key` |
| `--timeout SECS` | 600 | Max wait for a helper result before falling back |

`corefarmd gen-certs DIR` creates a farm CA plus helper and initiator certificates.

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
| `COREFARM_EXEC` | `corefarm` | Extra programs (`:` or `,` separated) that may run in the sandbox; set by `corefarm run --exec` |
| `COREFARM_NO_EXEC` | `corefarm` | Never use exec mode, only compile mode |
| `COREFARM_FS_TRACE` | `corefarm-helper` | File to log every file request of sandboxed jobs to, for debugging |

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

On Windows, clang and MinGW gcc are supported. MSVC `cl.exe` is not supported yet.

## Security

> [!WARNING]
> Without `--tls`, anyone who can reach a helper's port can submit jobs, and
> anyone on the network path can read and change traffic. Use `--tls` on any
> network you don't fully trust. Helpers are trusted to return correct
> results: a malicious helper can return malicious object files.

**Mutual TLS.** Create certificates once and copy them to each machine:

```sh
corefarmd gen-certs ~/.config/corefarm/tls      # ca.pem/.key, helper.pem/.key, initiator.pem/.key
corefarm-helper --listen 0.0.0.0:7700 --tls DIR # needs ca.pem, helper.pem, helper.key
corefarmd --helper buildbox1:7700 --tls DIR     # needs ca.pem, initiator.pem, initiator.key
```

Both sides verify the other against the farm CA. Keep `ca.key` off the
helpers; it's only needed to issue more certificates.

**What a sandboxed job can read.** `corefarmd` serves only:
- system directories (`/usr`, `/bin`, `/lib*`, `/opt`, `/etc/alternatives`, `/etc/ld.so.*`, `/nix/store`),
- the project: the nearest directory above the job's working directory that contains `.git`,
- directories given with `--export`.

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
initiator's files and a throwaway overlay for writes. The network is not
isolated yet. Compile-mode jobs only run known compiler names and refuse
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
policies, secret filtering, mutual TLS, fallbacks and scheduling. Set
`COREFARM_BIN=target/release` to skip the build step. Sandbox tests are
skipped where user namespaces or FUSE are unavailable, unless
`COREFARM_REQUIRE_SANDBOX=1` is set (as in CI).

```
crates/
  proto/             wire protocol, TLS, transport, shared helpers
  corefarm/          wrapper (args.rs: what can be distributed), `run` and the LD_PRELOAD shim
  corefarmd/         initiator daemon: scheduler (sched.rs), export policy (exports.rs)
  corefarm-helper/   helper: content cache (cas.rs), sandbox (sandbox.rs), FUSE view (vfs.rs)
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
| **M4** | Config file, coordinator with web UI (helper discovery, build monitor, adjustable donated cores, schedules), result cache with ccache-style keys (compiler + command line + preprocessed source) | |

Known limitations:
- Exec mode is Linux to Linux on the same CPU architecture. Other combinations use compile mode.
- Files are transferred whole. The first job on a fresh helper pays for large
  files such as `locale-archive`; later jobs read them from the cache.
- The sandbox does not isolate the network yet.
- In compile mode, helpers need the same compiler version as the initiator, and preprocessing uses initiator CPU.
- Helpers come from a static list.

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
| Result caching | planned (M4) | ❌ | ❌ | ✅ |

## License

Not chosen yet.
