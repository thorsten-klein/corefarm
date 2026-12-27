Cloud bursting
==============

This example adds cloud machines to a farm when builds queue up, and
removes them when they are idle. The coordinator decides *when*; two small
scripts of yours decide *how*, with whatever tool your cloud uses (AWS,
Azure or Google Cloud CLIs, Terraform, ``kubectl``, ...).

How it works
------------

* Every initiator reports its *demand* to the coordinator: jobs running on
  helpers plus jobs waiting for a slot.
* When a pool's demand has stayed above its offered slots for
  ``scale_up_after_secs``, the coordinator runs ``scale_up`` with
  ``COREFARM_POOL`` and ``COREFARM_WANTED_SLOTS`` (how many slots are
  missing).
* The script starts machines that run ``corefarm-helper --coordinator ...
  --pool <pool>``. They register within seconds of booting and get jobs.
* When a helper has run nothing for ``scale_down_idle_mins``, the
  coordinator runs ``scale_down`` with ``COREFARM_HELPER`` (its name). The
  script stops that machine if it is one of the cloud machines.
* Only one script runs at a time, and two runs are at least
  ``scale_interval_secs`` apart. Every run is in the coordinator's log and
  audit log.

See :ref:`autoscale` for the details.

Coordinator
-----------

.. code-block:: toml

   # /etc/corefarm/config.toml on the coordinator
   [coordinator]
   listen = "0.0.0.0:7690"
   tls = "/etc/corefarm/tls"
   scale_up = "/usr/local/bin/corefarm-scale-up"
   scale_down = "/usr/local/bin/corefarm-scale-down"
   scale_up_after_secs = 60
   scale_down_idle_mins = 20
   scale_interval_secs = 180

Cloud helpers
-------------

Build a machine image with ``corefarm-helper``, the farm's TLS files and a
service that starts the helper on boot (see
:doc:`../configuration/services`), using the instance name as the helper
name so ``scale_down`` knows what to stop:

.. code-block:: text

   ExecStart=/usr/local/bin/corefarm-helper --listen 0.0.0.0:7700 \
       --tls /etc/corefarm/tls --coordinator coord.example.com:7690 \
       --name %H --pool default

The machines must be reachable from the initiators on port 7700 (same
network or VPN), since jobs go directly from initiators to helpers.

Scale up
--------

One machine per 16 missing slots, at most four per run, named with a common
prefix (AWS CLI shown; the other clouds work the same way):

.. code-block:: sh

   #!/bin/sh
   # /usr/local/bin/corefarm-scale-up
   set -eu
   n=$(( (COREFARM_WANTED_SLOTS + 15) / 16 ))
   [ "$n" -gt 4 ] && n=4
   aws ec2 run-instances --launch-template LaunchTemplateName=corefarm-helper \
       --count "$n" \
       --tag-specifications "ResourceType=instance,Tags=[{Key=corefarm-pool,Value=$COREFARM_POOL}]" \
       > /dev/null

With Kubernetes, scale a deployment of helper pods instead:

.. code-block:: sh

   kubectl scale deployment/corefarm-helper --replicas=$(( $(kubectl get deployment/corefarm-helper \
       -o jsonpath='{.spec.replicas}') + (COREFARM_WANTED_SLOTS + 15) / 16 ))

Scale down
----------

The coordinator offers *every* idle helper, including workstations and
permanent build servers, so the script only acts on its own machines:

.. code-block:: sh

   #!/bin/sh
   # /usr/local/bin/corefarm-scale-down
   set -eu
   case "$COREFARM_HELPER" in
     ip-*) ;;                 # cloud instances are named after their private DNS name
     *) exit 0 ;;             # not ours: leave it alone
   esac
   id=$(aws ec2 describe-instances \
       --filters "Name=private-dns-name,Values=$COREFARM_HELPER*" "Name=tag-key,Values=corefarm-pool" \
       --query 'Reservations[].Instances[].InstanceId' --output text)
   [ -n "$id" ] && aws ec2 terminate-instances --instance-ids $id > /dev/null

Tips
----

* Scripts should return quickly: start or stop machines, don't wait for
  them. While a script runs, no other scale action starts.
* Test the scripts by hand with the variables set:
  ``COREFARM_POOL=default COREFARM_WANTED_SLOTS=20 /usr/local/bin/corefarm-scale-up``.
* A script that fails is logged with its exit status and the start of its
  stderr, and retried at the next opportunity, so make it safe to run
  again.
* Put a cap on the number of machines in the cloud itself (an auto scaling
  group's maximum size, a quota), so a wrong threshold can't run up a bill.
* Use :ref:`pools <pools>` to burst only for some initiators, for example
  CI: put CI daemons and the cloud helpers in pool ``ci``.
