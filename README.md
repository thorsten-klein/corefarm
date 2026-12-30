<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="doc/assets/logo-dark.svg">
    <img src="doc/assets/logo.svg" alt="corefarm: distributed builds on idle cores" width="520">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml"><img src="https://github.com/thorsten-klein/corefarm/actions/workflows/build.yml/badge.svg" alt="Build"></a>
  <a href="https://thorsten-klein.github.io/corefarm/"><img src="https://img.shields.io/badge/docs-gh--pages-2ea043" alt="Documentation"></a>
  <img src="https://img.shields.io/badge/platforms-linux%20%7C%20macOS%20%7C%20windows-2ea043" alt="Platforms: Linux, macOS, Windows">
  <img src="https://img.shields.io/badge/status-preview-d29922" alt="Status: preview">
</p>

<p align="center">
  <b>Turn the idle CPU cores on your network into one big build machine.</b><br>
  Keep your build system. Just wrap your build with <code>corefarm run</code>.
</p>

<p align="center">
  <a href="https://thorsten-klein.github.io/corefarm/">Documentation</a> ·
  <a href="https://thorsten-klein.github.io/corefarm/getting-started.html">Getting started</a> ·
  <a href="https://thorsten-klein.github.io/corefarm/installation.html#download">Download</a> ·
  <a href="https://thorsten-klein.github.io/corefarm/comparison.html">Comparison</a>
</p>

---

corefarm sends the compile jobs of your build to other machines on your network.
make, Ninja and CMake still decide what to build and in what order. corefarm only
changes **where** each compile runs.

Put `corefarm run --` in front of your build command (Linux):

```sh
corefarm run -- make
corefarm run -- cmake --build build
```

It catches every compiler call. It also tells make and CMake how many jobs the farm
can run, unless you set `-j` yourself. Ninja needs its own `-j`.

On macOS and Windows, set corefarm as the compiler wrapper. This also works on Linux:

```sh
make -j64 CC="corefarm gcc" CXX="corefarm g++"
```

> [!TIP]
> If your shell doesn't find `corefarm`, use the full path. On Linux it is
> `/opt/corefarm/corefarm`.

## Why corefarm?

- **Little to configure.** Set up each machine once. There is nothing to set up per
  project. `corefarm doctor` finds problems and shows how to fix them.
- **Local first.** Your own cores fill up first. Helpers take the rest.
- **Never breaks your build.** If a helper or the network fails, the job runs on your
  machine.
- **No compiler on the helpers (Linux).** Jobs run in a sandbox. It gets your compiler,
  headers and sources when a job needs them, and caches them.
- **Mixed systems.** Linux, macOS and Windows work together. A helper with clang can
  compile for all of them, also for MSVC
  ([Visual Studio guide](https://thorsten-klein.github.io/corefarm/examples/visual-studio.html)).
- **Web UI.** The optional [coordinator](https://thorsten-klein.github.io/corefarm/configuration/corefarm-coordinator.html)
  finds the helpers and shows all builds. You can change cores, pools, schedules and
  limits while builds run.
- **Result cache.** If you switch it on, a compile that ran before is not run again. The
  [cache](https://thorsten-klein.github.io/corefarm/cache.html) is on your machine, and
  can also be shared with your team and CI.
- **More than compiles.** Code generators and other tools can run on helpers, too.
  [Task files](https://thorsten-klein.github.io/corefarm/tasks.html) spread work without a build system, such as test shards.
- **Small.** Four programs of a few MB each, with no dependencies on Linux.

## How fast is it?

A full build of Catch2 (164 C++ files) on a laptop with 16 threads:

| Build | Time | Speed |
|---|---|---|
| One PC | 35.1 s | 1× |
| PC and one helper | 20.6 s | 1.7× |
| Result cache, nothing changed | 2.7 s | 13× |

More helpers and bigger projects can gain more. The [benchmark](https://thorsten-klein.github.io/corefarm/benchmark.html)
shows how we measured.

> [!NOTE]
> corefarm is a preview. Expect rough edges. `corefarm run` and the sandbox only work on
> Linux. For macOS there is no download yet: build it from source. The [roadmap](https://thorsten-klein.github.io/corefarm/roadmap.html) shows what comes next.

## Quick start

1. **Set up the first machine.** [Download](https://thorsten-klein.github.io/corefarm/installation.html#download)
   `corefarm-<version>-all-systems.tar.gz` and unpack it. Run `./setup.sh` (Windows:
   `setup.cmd`) and set a password for the web UI.
2. **Add the other machines.** Open `http://HOST:7680/` and click *Add a machine*. Run
   the shown command on each machine. On Linux it looks like this:

   ```sh
   curl -fsS http://HOST:7680/install.sh | sh -s CODE
   ```

3. **Check the setup:**

   ```sh
   corefarm doctor
   ```

4. **Build:**

   ```sh
   corefarm run -- make
   ```

At the end, corefarm shows where the jobs ran:

```text
[corefarm] build finished in 41.2 s: 412 jobs (380 remote, 32 local, ...)
```

The [getting started guide](https://thorsten-klein.github.io/corefarm/getting-started.html) explains each step, also without a
coordinator.

## How it works

A job runs in one of two modes. corefarm picks the best one for each helper.

- **Exec mode** (Linux). The helper runs your original command in a sandbox. The
  sandbox sees your machine's files, sent on demand and cached. The helper needs no
  compiler, headers or libraries.
- **Compile mode** (any OS). Your machine preprocesses the source. The helper
  compiles it with its own compiler and returns the object file.

The *initiator* is the machine where you start the build. A *helper* runs jobs for it. One
machine can be both.

| Program | Runs on | What it does |
|---|---|---|
| `corefarm` | initiator | Wraps a build (`corefarm run -- make`) or a single compiler (`corefarm gcc ...`). |
| `corefarmd` | initiator | Decides where each job runs and sends it there. Starts by itself when a build needs it. |
| `corefarm-helper` | helper | Runs the jobs of other machines. |
| `corefarm-coordinator` | any one machine (optional) | Knows all helpers and has the web UI. Jobs don't pass through it. |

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
| Benchmark | [Benchmark](https://thorsten-klein.github.io/corefarm/benchmark.html) |
| Something doesn't work | [Troubleshooting](https://thorsten-klein.github.io/corefarm/troubleshooting.html) |
| Build from source, tests, code layout | [Development](https://thorsten-klein.github.io/corefarm/development.html) |
| Milestones and known limitations | [Roadmap](https://thorsten-klein.github.io/corefarm/roadmap.html) |

## Comparison

[corefarm, distcc, icecream, sccache and Incredibuild](https://thorsten-klein.github.io/corefarm/comparison.html)
shows how they differ, and when another tool fits better.

## License

Copyright (c) 2026 Thorsten Klein. Licensed under the [MIT License](LICENSE).

You may use, change and share the code. One rule: every copy must keep the
copyright notice with the author's name and the license text, also if you
changed the code. See [NOTICE](NOTICE).
