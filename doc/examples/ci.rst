Continuous integration
======================

CI jobs are good farm customers: they build from scratch, often, and on
runners with few cores. This page shows how to use corefarm from GitHub
Actions, GitLab CI and Jenkins.

The pattern is the same everywhere:

.. code-block:: text

   CI runner (ephemeral)            your network
   ---------------------            ------------
   corefarm run -- make -j64
   corefarmd  ---------------------> coordinator  (finds helpers)
              ---------------------> helpers      (run the jobs)
   result cache  ------------------> remote cache (optional)

* The runner is an **initiator** only: it installs corefarm, starts
  ``corefarmd`` for the duration of the job and builds through ``corefarm``.
  Don't run helpers on ephemeral runners; they would leave the farm when the
  job ends, and hosted runners usually can't create the helper's sandbox.
* ``corefarmd`` gets its helpers from a :doc:`coordinator
  <../configuration/corefarm-coordinator>`, so CI configuration doesn't
  change when helpers come and go. Each job shows up in the coordinator's web
  UI as ``user@host``.
* All connections go **from** the runner to the farm. The runner must reach
  the coordinator and the helpers, but nothing needs to reach the runner.
* If the farm is unreachable, a secret is missing or ``corefarmd`` isn't
  running, every job compiles locally. A farm outage makes CI slower, never
  red.

Credentials
-----------

Use TLS (see :doc:`../security`) and give CI its own initiator certificate,
so that you can revoke it separately and the logs show which jobs came from
CI. On the machine with the farm CA:

.. code-block:: console

   $ corefarm certs issue --ca ~/corefarm-ca --role initiator --name ci --out ci-tls
   $ ls ci-tls
   ca.pem  initiator.key  initiator.pem

Store the three files as CI secrets. ``corefarmd --tls DIR`` expects exactly
these file names in ``DIR``. Or make a :ref:`join bundle <join-bundle>`
(``corefarm certs bundle --ca ~/corefarm-ca --name ci --coordinator
coord.example.com:7690``) and store the whole archive as one file secret. If
a runner or its secrets leak, ``corefarm certs revoke --ca ~/corefarm-ca ci``
and copy ``revoked.txt`` to the helpers and the coordinator (see
:ref:`revoke-certs`).

CI checks out into a different directory for every job
(``/builds/<id>/project``), so set :envvar:`COREFARM_CACHE_BASEDIR` to the
checkout directory (``$CI_PROJECT_DIR``, ``$GITHUB_WORKSPACE``,
``$WORKSPACE``) and developers set ``[cache] base_dir`` to theirs: then the
cache hits across all of them, also for ``-g`` builds (see :ref:`base-dir`).

The shared remote cache (``[cache]`` settings ``remote``, ``remote_token``
and ``remote_read_only``; see :doc:`../cache`) takes a token. Use two:

**read-write**
   for builds of protected branches (``main``, release branches) and for
   the warm-up job below. Only these builds store results.
**read-only**
   for pull requests and other untrusted builds. They get hits from the
   cache but can't store anything, so a pull request can't plant object
   files that later end up in a release build. Also set
   ``remote_read_only = true`` for them, so they don't even try.

Builds whose secrets aren't available (for example pull requests from forks
on GitHub) simply build without farm and remote cache.

Cache warm-up
-------------

Results are stored by the builds that produce them. To have a warm cache
when the working day starts, build the main branch on a schedule (nightly,
or on every push to ``main``) with the read-write token. Pull requests based
on a recent ``main`` then compile only what they changed.

Without a remote cache, the CI system's own cache can carry the local result
cache from one run to the next: point :envvar:`COREFARM_CACHE_DIR` at a
directory the CI system saves and restores (see the GitHub example).

.. note::

   The examples download corefarm from a :ref:`GitHub release <download>`. The package
   has the archives for all systems. The first ``tar`` takes out the one for Linux, the
   second one unpacks it.

GitHub Actions
--------------

Hosted runners (``ubuntu-latest``) work if they can reach your farm, for
example through a VPN step; otherwise use self-hosted runners in the farm's
network.

.. code-block:: yaml

   name: Build
   on:
     push:
       branches: [main]
     pull_request:
     schedule:
       - cron: "0 5 * * 1-5"     # warm the cache before the working day

   jobs:
     build:
       runs-on: [self-hosted, linux]
       env:
         COREFARM_VERSION: v0.1.1
         COREFARM_SOCKET: ${{ runner.temp }}/corefarm.sock
         COREFARM_CONFIG: ${{ runner.temp }}/corefarm.toml
         COREFARM_CACHE: "1"
       steps:
         - uses: actions/checkout@v4

         - name: Install corefarm
           run: |
             mkdir "$RUNNER_TEMP/bin"
             name=corefarm-$COREFARM_VERSION
             curl -fsSL "https://github.com/thorsten-klein/corefarm/releases/download/$COREFARM_VERSION/$name-all-systems.tar.gz" \
               | tar xzO "$name-all-systems/packages/$name-x86_64-unknown-linux-musl.tar.gz" \
               | tar xz --strip-components=1 -C "$RUNNER_TEMP/bin"
             echo "$RUNNER_TEMP/bin" >> "$GITHUB_PATH"

         - name: Start corefarmd
           env:
             CA: ${{ secrets.COREFARM_CA }}
             CERT: ${{ secrets.COREFARM_INITIATOR_CERT }}
             KEY: ${{ secrets.COREFARM_INITIATOR_KEY }}
             # Pull requests only read from the cache.
             CACHE_TOKEN: ${{ github.event_name == 'pull_request' && secrets.CACHE_TOKEN_RO || secrets.CACHE_TOKEN_RW }}
             READ_ONLY: ${{ github.event_name == 'pull_request' }}
           run: |
             if [ -z "$CA" ]; then echo "no farm credentials, building locally"; exit 0; fi
             tls="$RUNNER_TEMP/corefarm-tls"
             mkdir -m 700 "$tls"
             printf '%s\n' "$CA" > "$tls/ca.pem"
             printf '%s\n' "$CERT" > "$tls/initiator.pem"
             printf '%s\n' "$KEY" > "$tls/initiator.key"
             cat > "$COREFARM_CONFIG" <<EOF
             [daemon]
             coordinator = "coord.example.com:7690"
             tls = "$tls"
             local_slots = $(nproc)

             [cache]
             enabled = true
             remote = "cache.example.com:7691"
             remote_token = "$CACHE_TOKEN"
             remote_read_only = $READ_ONLY
             EOF
             corefarmd > "$RUNNER_TEMP/corefarmd.log" 2>&1 &
             for _ in $(seq 50); do [ -S "$COREFARM_SOCKET" ] && break; sleep 0.1; done

         - name: Build
           run: corefarm run -- make -j64

         - name: corefarmd log
           if: always()
           run: cat "$RUNNER_TEMP/corefarmd.log" || true

Adjust the ``remote`` address to your cache server. Without a remote cache,
drop the three ``remote*`` lines and keep the local cache between runs
instead:

.. code-block:: yaml

         - uses: actions/cache@v4
           with:
             path: ${{ runner.temp }}/corefarm-cache
             key: corefarm-${{ runner.os }}-${{ github.sha }}
             restore-keys: corefarm-${{ runner.os }}-
         # and in the job's env:  COREFARM_CACHE_DIR: ${{ runner.temp }}/corefarm-cache

The job doesn't need to stop ``corefarmd``: the runner ends it with the job.

GitLab CI
---------

Store the certificates as variables of type *File* (``COREFARM_CA``,
``COREFARM_INITIATOR_CERT``, ``COREFARM_INITIATOR_KEY``) and the cache tokens
as masked variables; make the read-write token (``CACHE_TOKEN_RW``) a
*protected* variable, so only protected branches see it.

.. code-block:: yaml

   build:
     image: debian:bookworm
     variables:
       COREFARM_VERSION: v0.1.1
       COREFARM_SOCKET: /tmp/corefarm.sock
       COREFARM_CACHE: "1"
     before_script:
       - apt-get update -qq && apt-get install -y -qq curl make gcc
       - curl -fsSL "https://github.com/thorsten-klein/corefarm/releases/download/$COREFARM_VERSION/corefarm-$COREFARM_VERSION-all-systems.tar.gz"
           | tar xzO "corefarm-$COREFARM_VERSION-all-systems/packages/corefarm-$COREFARM_VERSION-x86_64-unknown-linux-musl.tar.gz"
           | tar xz --strip-components=1 -C /usr/local/bin
       - mkdir -m 700 /tmp/tls
       - cp "$COREFARM_CA" /tmp/tls/ca.pem
       - cp "$COREFARM_INITIATOR_CERT" /tmp/tls/initiator.pem
       - cp "$COREFARM_INITIATOR_KEY" /tmp/tls/initiator.key
       - |
         if [ -n "$CACHE_TOKEN_RW" ]; then token=$CACHE_TOKEN_RW ro=false; else token=$CACHE_TOKEN_RO ro=true; fi
         cat > /tmp/corefarm.toml <<EOF
         [daemon]
         coordinator = "coord.example.com:7690"
         tls = "/tmp/tls"
         [cache]
         enabled = true
         remote = "cache.example.com:7691"
         remote_token = "$token"
         remote_read_only = $ro
         EOF
       - export COREFARM_CONFIG=/tmp/corefarm.toml
       - corefarmd > /tmp/corefarmd.log 2>&1 &
       - for i in $(seq 50); do [ -S "$COREFARM_SOCKET" ] && break; sleep 0.1; done
     script:
       - corefarm run -- make -j64
     after_script:
       - cat /tmp/corefarmd.log || true

``corefarm run`` works in containers without extra privileges: only helpers
need user namespaces, and they run outside CI. A scheduled pipeline on
``main`` (*Build > Pipeline schedules*) warms the cache.

Jenkins
-------

With the certificates as *Secret file* credentials and the tokens as
*Secret text* (``stripIndent()`` keeps the here-document's ``EOF`` at the
start of its line):

.. code-block:: groovy

   pipeline {
     agent { label 'linux' }
     environment {
       COREFARM_SOCKET = "${env.WORKSPACE_TMP}/corefarm.sock"
       COREFARM_CONFIG = "${env.WORKSPACE_TMP}/corefarm.toml"
       COREFARM_CACHE  = '1'
     }
     triggers { cron(env.BRANCH_NAME == 'main' ? 'H 5 * * 1-5' : '') }   // cache warm-up
     stages {
       stage('Build') {
         steps {
           withCredentials([
             file(credentialsId: 'corefarm-ca', variable: 'CA'),
             file(credentialsId: 'corefarm-initiator-cert', variable: 'CERT'),
             file(credentialsId: 'corefarm-initiator-key', variable: 'KEY'),
             string(credentialsId: env.BRANCH_NAME == 'main' ? 'corefarm-cache-rw' : 'corefarm-cache-ro',
                    variable: 'CACHE_TOKEN'),
           ]) {
             sh '''
               set -e
               mkdir -p "$WORKSPACE_TMP/bin"; export PATH="$WORKSPACE_TMP/bin:$PATH"
               command -v corefarm || curl -fsSL https://github.com/thorsten-klein/corefarm/releases/download/v0.1.1/corefarm-v0.1.1-all-systems.tar.gz \
                 | tar xzO corefarm-v0.1.1-all-systems/packages/corefarm-v0.1.1-x86_64-unknown-linux-musl.tar.gz \
                 | tar xz --strip-components=1 -C "$WORKSPACE_TMP/bin"
               tls="$WORKSPACE_TMP/tls"; mkdir -p -m 700 "$tls"
               cp "$CA" "$tls/ca.pem"; cp "$CERT" "$tls/initiator.pem"; cp "$KEY" "$tls/initiator.key"
               ro=true; [ "$BRANCH_NAME" = main ] && ro=false
               cat > "$COREFARM_CONFIG" <<EOF
               [daemon]
               coordinator = "coord.example.com:7690"
               tls = "$tls"
               [cache]
               enabled = true
               remote = "cache.example.com:7691"
               remote_token = "$CACHE_TOKEN"
               remote_read_only = $ro
               EOF
               corefarmd > "$WORKSPACE_TMP/corefarmd.log" 2>&1 &
               trap 'kill $!' EXIT
               for i in $(seq 50); do [ -S "$COREFARM_SOCKET" ] && break; sleep 0.1; done
               corefarm run -- make -j64
             '''.stripIndent()
           }
         }
       }
     }
   }

On static Jenkins agents, you can instead run ``corefarmd`` permanently as a
service of the agent's user (see :doc:`../configuration/services`) and drop
the start and stop lines; the job then only needs ``corefarm run``.

Tips
----

* Set ``local_slots`` to the runner's CPU count (the default), so small jobs
  don't wait for the network, and use a high ``-j`` so helpers stay busy.
* Keep the runner's toolchain in the image rather than installing it per job:
  helpers cache the files they fetch by content, so an unchanged image means
  no toolchain transfers after the first build.
* ``COREFARM_VERBOSE=1`` shows where each job ran in the build log.
