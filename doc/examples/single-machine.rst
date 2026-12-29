Try it on one machine
=====================

You can see every part of corefarm working without a second machine: run a
helper on loopback and tell the daemon to use no local slots, so every compile
goes through the helper.

.. code-block:: console

   $ /opt/corefarm/corefarm-helper --listen 127.0.0.1:7700 --slots 4 &
   [corefarm-helper] listening on 127.0.0.1:7700 (slots: 4, sandbox: yes, tls: no)

   $ /opt/corefarm/corefarmd --local-slots 0 --helper 127.0.0.1:7700=4 &
   [corefarmd] helper 127.0.0.1:7700: linux/x86_64, sandbox: yes, slots: 4
   [corefarmd] listening on /run/user/1000/corefarm.sock (local slots: 0, ...)

Build a small project:

.. code-block:: console

   $ mkdir -p demo/src && cd demo && git init -q
   $ cat > src/hello.c <<'EOF'
   #include <stdio.h>
   int main(void) { puts("hello from the farm"); return 0; }
   EOF
   $ /opt/corefarm/corefarm gcc -O2 -c src/hello.c -o hello.o
   $ gcc hello.o -o hello && ./hello
   hello from the farm

The daemon's log shows the job ran in the helper's sandbox:

.. code-block:: text

   [corefarmd] remote 127.0.0.1:7700 exec src/hello.c 2175ms (served 35880 KiB)

Run the compile again: it's much faster, and ``served`` drops to a few KiB,
because the helper now has gcc, its libraries and the system headers in its
content cache:

.. code-block:: text

   [corefarmd] remote 127.0.0.1:7700 exec src/hello.c 95ms (served 1 KiB)

Try compile mode
----------------

.. code-block:: console

   $ COREFARM_NO_EXEC=1 /opt/corefarm/corefarm gcc -O2 -c src/hello.c -o hello.o

.. code-block:: text

   [corefarmd] remote 127.0.0.1:7700 compile src/hello.c 61ms

See a fallback
--------------

Include a header from outside the project:

.. code-block:: console

   $ mkdir -p ../elsewhere && echo '#define X 1' > ../elsewhere/x.h
   $ COREFARM_VERBOSE=1 /opt/corefarm/corefarm gcc -I../elsewhere -include x.h -c src/hello.c -o hello.o
   corefarm: job used /home/me/elsewhere/x.h, which is not exported; add `exports = ["~/elsewhere"]` to [daemon] in /home/me/.config/corefarm/config.toml and restart corefarmd, or build with `corefarm run --export ~/elsewhere`; running locally

Restart ``corefarmd`` with ``--export ../elsewhere`` and the job runs remotely
again.

Clean up
--------

.. code-block:: console

   $ kill %1 %2
