<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo-dark.svg">
    <img src="docs/logo.svg" alt="corefarm: distributed builds on idle cores" width="520">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml/badge.svg" alt="Build"></a>
  <img src="https://img.shields.io/badge/platforms-linux%20%7C%20macOS%20%7C%20windows-2ea043" alt="Platforms: Linux, macOS, Windows">
  <img src="https://img.shields.io/badge/status-M0%20preview-d29922" alt="Status: M0 preview">
</p>

<p align="center">
  <b>Turn the idle CPU cores on your network into one big build machine.</b><br>
  Keep your build system. Prefix your compiler. Run <code>make -j64</code>.
</p>

---

corefarm spreads C and C++ compile jobs from your machine across helper
machines on your network. Your build system stays the same: make, Ninja and
CMake all still decide what to build and in what order. corefarm only changes
**where** each compile runs.

```sh
make -j64 CC="corefarm gcc" CXX="corefarm g++"
```

- **No config files.** Nothing to declare, nothing to keep in sync with your build.
- **Local first.** Your own cores fill up first; helpers take the overflow.
- **Never breaks your build.** Any failure (helper down, network gone, daemon not
  running) falls back to compiling that one job locally.
- **Cross-platform.** Linux, macOS and Windows binaries all speak the same protocol.
  Any helper with clang can compile for any initiator's target.
- **Tiny.** Three binaries under 1 MB each; the Linux builds are fully static.

> [!NOTE]
> corefarm is at milestone **M0**. It distributes compiles distcc-style:
> preprocess locally, compile remotely. The [roadmap](#roadmap) leads to process
> virtualization: helpers without any toolchain installed, and distribution of
> arbitrary processes, not just compilers.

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

```
 initiator (your machine)                               helper
┌────────────────────────────────────────────┐        ┌────────────────────────┐
│ make -j64                                  │        │ corefarm-helper        │
│  └─ corefarm gcc -c a.c -o a.o             │        │                        │
│       │ 1. ask for a slot                  │        │                        │
│       ▼                                    │        │                        │
│     corefarmd                              │        │                        │
│       ├─ local slot free → run gcc here    │        │                        │
│       └─ else helper slot:                 │  TCP   │                        │
│          2. preprocess locally (gcc -E)    │        │                        │
│          3. send preprocessed source ──────┼───────▶│ 4. gcc -c input.i      │
│          6. write a.o ◀────────────────────┼────────┼─ 5. object + output    │
└────────────────────────────────────────────┘        └────────────────────────┘
```

| Binary | Runs on | Role |
|---|---|---|
| `corefarm` | initiator | Compiler wrapper. Asks `corefarmd` for a slot, preprocesses, writes the returned object file. |
| `corefarmd` | initiator | Scheduler daemon. Hands out local slots first, then helper slots. Forwards jobs and handles failures. |
| `corefarm-helper` | helper | Compiles preprocessed sources, each job in its own scratch directory. |

Compiler output (warnings, errors) appears exactly as it would locally, with
your original file names and line numbers. Exit codes are passed through
unchanged.

## Install

### Prebuilt binaries

Download the archive for your platform from the
[releases page](https://github.com/thorsten-klein/corefarm/releases):

| Platform | Archive |
|---|---|
| Linux x86_64 (static) | `corefarm-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux aarch64 (static) | `corefarm-<version>-aarch64-unknown-linux-musl.tar.gz` |
| macOS Apple Silicon | `corefarm-<version>-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `corefarm-<version>-x86_64-apple-darwin.tar.gz` |
| Windows x86_64 | `corefarm-<version>-x86_64-pc-windows-msvc.zip` |

Each archive contains all three binaries. Put them on your `PATH`.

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

Helpers need the same compiler (name and version) as the initiator, or clang
(see [Cross-platform](#cross-platform)).

**2. Start the daemon** on your machine:

```sh
corefarmd --local-slots 8 \
          --helper buildbox1:7700=16 \
          --helper buildbox2:7700=16 &
```

**3. Build** with a parallelism level that matches all slots combined:

```sh
make -j40 CC="corefarm gcc" CXX="corefarm g++"
```

`corefarmd` logs one line per job, so you can watch where work goes:

```
[corefarmd] local src/main.c 212ms
[corefarmd] remote buildbox1:7700 src/parser.c 340ms
[corefarmd] remote buildbox2:7700 src/lexer.c 298ms
```

## Usage

### Build systems

| Build system | How |
|---|---|
| make | `make -jN CC="corefarm gcc" CXX="corefarm g++"` |
| CMake | `cmake -DCMAKE_C_COMPILER_LAUNCHER=corefarm -DCMAKE_CXX_COMPILER_LAUNCHER=corefarm ..` |
| Ninja (via CMake) | as above, then `ninja -jN` |
| Autotools | `./configure CC="corefarm gcc" CXX="corefarm g++"` |

### What gets distributed

Single-source compiles (`-c`) of C and C++ with gcc or clang. These run locally:

- linking and anything without `-c`
- `-E`, `-S`, `-M`, `-MM`, `-fsyntax-only`
- `-x <lang>`, response files (`@file`), `-save-temps`
- host-dependent flags such as `-march=native`

Dependency files from `-MD` and `-MMD` are written during local preprocessing,
so incremental builds keep working.

### `corefarmd` options

| Option | Default | Meaning |
|---|---|---|
| `--socket ENDPOINT` | see below | Where `corefarm` connects |
| `--local-slots N` | CPU count | Jobs run locally before helpers are used. `0` sends everything remote. |
| `--helper ADDR[=SLOTS]` | slots: 4 | Helper address and slot count. Repeatable. |
| `--timeout SECS` | 600 | Max wait for a helper result before falling back |

A helper that fails is skipped for 30 seconds. If no local slots are configured
and no helper is reachable, jobs run locally anyway instead of waiting.

### `corefarm-helper` options

| Option | Default | Meaning |
|---|---|---|
| `--listen ADDR` | `127.0.0.1:7700` | TCP address. Loopback by default, see [Security](#security). |
| `--slots N` | CPU count | Concurrent jobs |
| `--workdir DIR` | `$TMPDIR/corefarm-helper` | Scratch space for jobs |

### Environment

| Variable | Used by | Meaning |
|---|---|---|
| `COREFARM_SOCKET` | `corefarm`, `corefarmd` | Daemon endpoint. Unix: socket path, default `$XDG_RUNTIME_DIR/corefarm.sock` or `/tmp/corefarm-<uid>.sock`. Windows: loopback `host:port`, default `127.0.0.1:7799`. |
| `COREFARM_VERBOSE` | `corefarm` | Print why a job fell back to local |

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
> **M0 has no authentication and no encryption.** Anyone who can reach a
> helper's port can make it run a compiler with arguments of their choosing.
> The helper's argument filter is a sanity check, not a sandbox. A malicious
> helper can return arbitrary object files. Use corefarm only on a trusted,
> isolated network.

What's in place:
- `corefarm-helper` listens on loopback unless told otherwise, and warns when bound elsewhere.
- Helpers only run known compiler names, and refuse plugin, spec, wrapper and output-path flags.
- On Unix, the daemon socket is created with mode `0600`.
- On Windows, the daemon only binds loopback, but any local user can connect to it.

Mutual TLS and sandboxing are on the [roadmap](#roadmap).

## Development

```sh
cargo test                                      # unit tests: arg parsing, wire format, cross-target
python3 tests/smoke.py --bin target/release     # helper + daemon + wrapper on this machine (any OS)
tests/e2e/run.sh                                # make project via 2 helpers, fallback paths (Linux/macOS)
```

The e2e test builds a sample C/C++ project through two local helpers and checks:
- the result matches a plain build
- dependency files are correct
- compile errors keep their file names
- the build survives dead helpers and a dead daemon

```
crates/
  proto/             wire protocol, transport, shared helpers
  corefarm/          compiler wrapper; args.rs decides what can be distributed
  corefarmd/         initiator daemon and scheduler
  corefarm-helper/   helper daemon
tests/
  smoke.py           portable smoke test
  e2e/               make-based end-to-end test and sample project
.github/workflows/
  ci.yml             fmt, clippy, tests, smoke and e2e on Linux, macOS, Windows
  build.yml          release archives for 5 targets, GitHub release on v* tags
```

## Roadmap

| Milestone | Scope | |
|---|---|---|
| **M0** | Preprocess locally, compile remotely, local-first scheduling, per-job fallback, cross-platform | ✅ |
| **M1** | Helpers see the initiator's file tree through a FUSE virtual root and overlayfs sandbox. No toolchain needed on helpers. | |
| **M2** | Persistent content-addressed cache, metadata cache, mutual TLS, compression | |
| **M3** | Process interception (`LD_PRELOAD`): any build system and any process type, no `CC=` needed | |
| **M4** | Coordinator for helper discovery, build monitor (Perfetto traces), build cache from recorded inputs | |

Known M0 limitations:
- Helpers need the same compiler version as the initiator. A version mismatch can change generated code silently.
- Preprocessing uses initiator CPU.
- No compression, no connection reuse, no caching.
- Helpers come from a static list.

## Comparison

| | corefarm (M0) | distcc | icecream | sccache |
|---|---|---|---|---|
| Distributes compiles | ✅ | ✅ | ✅ | ✅ (dist mode) |
| Local-first scheduling | ✅ | partial (`localhost` in host list) | ✅ | ❌ |
| Per-job local fallback | ✅ | ✅ | ✅ | ✅ |
| Windows initiators | ✅ | ❌ | ❌ | partial |
| Mixed-OS pools via clang | ✅ | ❌ | partial | ❌ |
| Toolchain-free helpers | planned (M1) | ❌ | ships toolchain tarballs | ships toolchain tarballs |
| Any process, not just compiles | planned (M3) | ❌ | ❌ | ❌ |
| Caching | planned (M2) | ❌ | ❌ | ✅ |

## License

Not chosen yet.
