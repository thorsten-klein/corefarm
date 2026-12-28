#!/bin/sh
# Sets up corefarm services from the unpacked Linux archive, all in one
# directory (default: /opt/corefarm). Asks for what it needs; every answer can
# also be given as an option. Run it again to upgrade.
#
#   ./setup.sh
#
# Outside that directory it only adds the `corefarm` user, the systemd links
# and, if wanted, ufw rules.
set -eu

usage() {
    cat <<EOT
usage: setup.sh [OPTIONS]
       setup.sh --uninstall [--prefix DIR]

Asks for every value that is not given as an option.

  --coordinator, --no-coordinator   run the coordinator on this machine?
  --helper, --no-helper             run a helper on this machine?
  --prefix DIR       where to install (default: /opt/corefarm)
  --address HOST     name or IP under which other machines reach this one
                     (default: this machine's main IP)
  --join CODE        join code from the coordinator: gives its address and the certificates.
                     Or just HOST:PORT, with --tls or --no-tls
  --slots N          jobs the helper runs at once (default: number of CPUs)
  --tls DIR          use existing certificates: ca.pem, helper.pem and helper.key in DIR
  --new-certs        create new certificates (default with --coordinator)
  --no-tls           no certificates: anyone on the network can run jobs here
  --user NAME        create a join code for a developer machine
  --no-user          don't create one
  --firewall, --no-firewall         open the ports in ufw?
  --no-start         install only, don't enable or start the services
  -y, --yes          don't ask, use the defaults
  --uninstall        stop the services and remove their systemd links
  -h, --help         show this help

An existing config.toml and existing certificates are kept.
EOT
}

die() {
    echo "setup.sh: $*" >&2
    exit 1
}

src=$(cd "$(dirname "$0")" && pwd)
for arg in "$@"; do
    case $arg in
        -h | --help)
            usage
            exit 0
            ;;
        *) ;;
    esac
done
if [ "$(id -u)" -ne 0 ]; then
    command -v sudo >/dev/null 2>&1 || die "needs root"
    echo "corefarm setup needs root, using sudo"
    exec sudo sh "$src/setup.sh" "$@"
fi

prefix=
coordinator=
helper=
address=
join=
slots=
tls=
code=
certs= # path, code, new, none or keep
user=
want_user=
firewall=
start=yes
uninstall=no
interactive=no
[ ! -t 0 ] || interactive=yes

while [ $# -gt 0 ]; do
    case $1 in
        --prefix | --address | --join | --slots | --tls | --user)
            [ -n "${2:-}" ] || die "$1 needs a value"
            case $1 in
                --prefix) prefix=${2%/} ;;
                --address) address=$2 ;;
                --join) join=$2 ;;
                --slots) slots=$2 ;;
                --tls) tls=$2 certs=path ;;
                --user) user=$2 want_user=yes ;;
                *) die "unknown option: $1" ;;
            esac
            shift
            ;;
        --coordinator) coordinator=yes ;;
        --no-coordinator) coordinator=no ;;
        --helper) helper=yes ;;
        --no-helper) helper=no ;;
        --new-certs) certs=new ;;
        --no-tls) certs=none ;;
        --no-user) want_user=no ;;
        --firewall) firewall=yes ;;
        --no-firewall) firewall=no ;;
        --no-start) start=no ;;
        -y | --yes) interactive=no ;;
        --uninstall) uninstall=yes ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
done

# Checks for values; they print what is wrong.
ok_prefix() {
    case $1 in
        *[!A-Za-z0-9/._-]*) echo "only letters, digits and / . _ - are allowed" ;;
        /home/* | /root/* | /tmp/* | /run/*) echo "the services can't run from there" ;;
        /*/*) return 0 ;;
        *) echo "must be a directory of its own, like /opt/corefarm" ;;
    esac
    return 1
}
ok_host() {
    case $1 in
        '' | *[!A-Za-z0-9._-]*) echo "must be a host name or IP address" ;;
        *) return 0 ;;
    esac
    return 1
}
# The coordinator's address, or a join code: HOST:PORT/SECRET-PIN.
ok_join() {
    case $1 in
        */*)
            digits=${1##*/}
            case $digits in
                *[!0-9a-f-]*) digits= ;;
                *) ;;
            esac
            if [ "${#digits}" -ne 65 ]; then
                echo "the join code is not complete"
                return 1
            fi
            ;;
        *) ;;
    esac
    case ${1%/*} in
        *[!A-Za-z0-9.:_-]* | :* | *: | *:*[!0-9]*) ;;
        *:*) return 0 ;;
        *) ;;
    esac
    echo "must be a join code, or HOST:PORT like buildbox1:7690"
    return 1
}
ok_slots() {
    case $1 in
        '' | 0* | *[!0-9]*) echo "must be a number above 0" ;;
        *) return 0 ;;
    esac
    return 1
}
ok_user() {
    case $1 in
        '' | [.-]* | *[!A-Za-z0-9._-]*) echo "only letters, digits and . _ - are allowed" ;;
        *) return 0 ;;
    esac
    return 1
}
ok_user_or_none() {
    [ "$1" = - ] || ok_user "$1"
}
ok_tls() {
    path=$1
    for f in ca.pem helper.pem helper.key; do
        [ -f "$path/$f" ] || { echo "$path/$f is missing"; return 1; }
    done
}
ok_tls_or_new() {
    [ "$1" = new ] || ok_tls "$1"
}
# check OPTION VALUE CHECK: for values given as options.
check() {
    option=$1
    value=$2
    checker=$3
    [ -z "$value" ] || why=$("$checker" "$value") || die "$option $value: $why"
}

# ask VAR QUESTION DEFAULT CHECK: only when VAR is empty.
ask() {
    eval "answer=\$$1"
    [ -z "$answer" ] || return 0
    while :; do
        answer=$3
        if [ "$interactive" = yes ]; then
            printf '%s%s: ' "$2" "${3:+ [$3]}"
            read -r answer || die "aborted"
            [ -n "$answer" ] || answer=$3
        fi
        if why=$("$4" "$answer"); then break; fi
        [ "$interactive" = yes ] || die "$2: $why (see --help)"
        echo "  $why"
    done
    eval "$1=\$answer"
}
ok_yes_no() {
    case $1 in
        yes | no | y | n | Y | N) return 0 ;;
        *) echo "please answer yes or no" ;;
    esac
    return 1
}
ask_yes_no() {
    ask "$1" "$2" "$3" ok_yes_no
    eval "case \$$1 in [yY]*) $1=yes ;; *) $1=no ;; esac"
}

check --prefix "$prefix" ok_prefix
check --address "$address" ok_host
check --join "$join" ok_join
check --slots "$slots" ok_slots
check --tls "$tls" ok_tls
check --user "$user" ok_user
command -v systemctl >/dev/null 2>&1 || die "needs systemd"

units_dir=/etc/systemd/system
# ours NAME: is the service installed from $prefix?
ours() {
    [ "$(readlink "$units_dir/$1.service")" = "$prefix/systemd/$1.service" ]
}

if [ "$uninstall" = yes ]; then
    prefix=${prefix:-/opt/corefarm}
    for name in corefarm-helper corefarm-coordinator; do
        ours "$name" || continue
        systemctl disable --now "$name.service"
        echo "removed $name.service"
    done
    echo "Files are kept. To delete them: sudo rm -r $prefix && sudo userdel corefarm"
    exit 0
fi

binaries="corefarm corefarmd corefarm-helper corefarm-coordinator"
for f in $binaries systemd/corefarm-helper.service systemd/corefarm-coordinator.service; do
    [ -f "$src/$f" ] || die "$src/$f is missing; run setup.sh from the unpacked archive"
done

# 1. Ask for everything first; nothing is changed until all answers are there.
ask prefix "Install directory" /opt/corefarm ok_prefix
config=$prefix/config.toml
has_section() {
    [ -f "$config" ] && grep -q "^[[:space:]]*\[$1\]" "$config"
}
installed() {
    if ours "$1"; then echo yes; else echo no; fi
}
default=$(installed corefarm-coordinator)
[ "$interactive" = no ] || [ -e "$config" ] || default=yes
ask_yes_no coordinator "Run the coordinator here? One machine per farm (yes/no)" "$default"
default=$(installed corefarm-helper)
[ "$interactive" = no ] || [ -e "$config" ] || default=yes
ask_yes_no helper "Run build jobs here, as a helper? (yes/no)" "$default"

services=
[ "$coordinator" = no ] || services="$services corefarm-coordinator"
[ "$helper" = no ] || services="$services corefarm-helper"
[ -n "$services" ] || die "nothing to do: choose the coordinator, a helper or both (see --help)"
for name in $services; do
    if [ -e "$units_dir/$name.service" ] && ! ours "$name"; then
        die "$units_dir/$name.service belongs to another installation; remove it first"
    fi
done

if [ "$coordinator" = yes ]; then
    ip=$(ip -4 route get 192.0.2.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p') || ip=
    ask address "Name or IP under which other machines reach this one" "$ip" ok_host
fi
# use_code: takes a join code apart.
use_code() {
    case $join in
        */*)
            [ -z "$certs" ] || die "a join code brings the certificates; leave out --tls, --new-certs and --no-tls"
            code=$join
            join=${join%/*}
            certs=code
            ;;
        *) ;;
    esac
}
use_code
[ -z "$code" ] || [ "$coordinator" = no ] || die "a join code is for helpers of another coordinator"
if [ "$helper" = yes ]; then
    if has_section helper; then
        [ -z "$join$slots" ] || echo "note: $config already has [helper]; --join and --slots are ignored"
    else
        # Over 127.0.0.1 the coordinator can't see our real address, so the
        # helper must announce it (advertise, below).
        [ "$coordinator" = no ] || join=${join:-127.0.0.1:7690}
        if [ -z "$join" ]; then
            ask join "Join code from the coordinator (or its HOST:PORT)" "" ok_join
            use_code
        fi
        ask slots "Jobs to run at once" "$(getconf _NPROCESSORS_ONLN)" ok_slots
    fi
fi

if [ -z "$certs" ]; then
    if [ -f "$prefix/tls/helper.key" ]; then
        certs=keep
    elif [ -f "$config" ] && ! grep -q '^[[:space:]]*tls' "$config"; then
        certs=none # set up with --no-tls before
    elif [ "$coordinator" = yes ]; then
        ask tls "Certificates: 'new' to create them, or the directory of existing ones" new ok_tls_or_new
        certs=path
        [ "$tls" != new ] || certs=new
    else
        ask tls "Directory with ca.pem, helper.pem and helper.key" "" ok_tls
        certs=path
    fi
fi
if [ "$certs" = new ]; then
    [ "$coordinator" = yes ] || die "--new-certs is for the coordinator; use a join code here"
    [ ! -e "$prefix/ca" ] || die "$prefix/ca exists already; leave out --new-certs to keep the certificates"
fi

# Join codes need the CA, which only --new-certs leaves on this machine.
if [ "$certs" != new ] && [ ! -f "$prefix/ca/ca.key" ]; then
    [ "$want_user" != yes ] || die "--user needs the coordinator and its CA in $prefix/ca"
    want_user=no
elif [ "$coordinator" = no ]; then
    want_user=no
fi
if [ -z "$want_user" ] && [ "$interactive" = yes ]; then
    default=-
    [ "$certs" != new ] || default=${SUDO_USER:-developer}
    ask user "Create a join code for a developer: name (- for none)" "$default" ok_user_or_none
    [ "$user" != - ] || user=
fi

ports=
[ "$coordinator" = no ] || ports="$ports 7690"
[ "$helper" = no ] || ports="$ports 7700"
if command -v ufw >/dev/null 2>&1 && LC_ALL=C ufw status 2>/dev/null | grep -q '^Status: active'; then
    default=no
    [ "$interactive" = no ] || default=yes
    ask_yes_no firewall "Open TCP port(s)$ports in ufw? (yes/no)" "$default"
else
    firewall=none
fi

# 2. Install.
# put MODE OWNER SOURCE DEST: replaces DEST by rename, so running programs
# keep their file and SOURCE may be DEST.
put() {
    install -m "$1" -o "$2" "$3" "$4.new"
    mv -f "$4.new" "$4"
}
echo
if ! getent passwd corefarm >/dev/null 2>&1; then
    nologin=/usr/sbin/nologin
    [ -x "$nologin" ] || nologin=/sbin/nologin
    useradd --system --user-group --home-dir "$prefix/state" --shell "$nologin" \
        --comment "corefarm services" corefarm
fi
install -d -o root -g root -m 0755 "$prefix" "$prefix/systemd"
install -d -o corefarm -g corefarm -m 0750 "$prefix/state" "$prefix/state/helper"
install -d -o corefarm -g corefarm -m 0700 "$prefix/state/join"
install -d -o corefarm -g corefarm -m 0700 "$prefix/tls"
for f in $binaries; do
    put 0755 root "$src/$f" "$prefix/$f"
done

if [ "$certs" = new ]; then
    install -d -o root -g root -m 0700 "$prefix/ca"
    "$prefix/corefarm" certs init "$prefix/ca" >/dev/null
    tls=$prefix/ca
fi
if [ "$certs" = code ]; then
    tls=$(mktemp -d)
    trap 'rm -rf "$tls"' EXIT
    "$prefix/corefarm" certs join "$code" --role helper --out "$tls" >/dev/null || die "can't join with this code"
fi
if [ "$certs" = new ] || [ "$certs" = path ] || [ "$certs" = code ]; then
    for f in ca.pem helper.pem helper.key revoked.txt; do
        [ ! -f "$tls/$f" ] || put 0600 corefarm "$tls/$f" "$prefix/tls/$f"
    done
fi
# What `corefarm certs invite` needs to know, now and later.
if [ "$coordinator" = yes ] && [ -d "$prefix/ca" ]; then
    {
        echo "coordinator = \"$address:7690\""
        echo "join_dir = \"$prefix/state/join\""
    } >"$prefix/ca/invite.toml"
fi
# invite OPTION...: prints a join code.
invite() {
    "$prefix/corefarm" certs invite --ca "$prefix/ca" "$@"
}
helper_code=
user_code=
if [ "$certs" = new ]; then helper_code=$(invite --helper-machine); fi
if [ -n "$user" ]; then user_code=$(invite --name "$user"); fi

for name in $services; do
    unit=$prefix/systemd/$name.service
    sed -e "s#/usr/bin/#$prefix/#g" -e "s#/etc/corefarm/#$prefix/#g" \
        -e "s#/var/lib/corefarm#$prefix/state#g" -e '/^StateDirectory=/d' \
        "$src/systemd/$name.service" >"$unit.new"
    chmod 0644 "$unit.new"
    mv -f "$unit.new" "$unit"
done

tls_line() {
    [ "$certs" = none ] || echo "tls = \"$prefix/tls\""
}
if [ ! -e "$config" ]; then
    echo "# Reference: https://thorsten-klein.github.io/corefarm/configuration/config-file.html" >"$config"
    chmod 0644 "$config"
fi
if [ "$coordinator" = yes ] && ! has_section coordinator; then
    {
        echo
        echo "[coordinator]"
        echo 'listen = "0.0.0.0:7690"'
        echo 'ui = "127.0.0.1:7680"   # no login: keep on loopback, tunnel with ssh -L'
        tls_line
    } >>"$config"
fi
if [ "$helper" = yes ] && ! has_section helper; then
    {
        echo
        echo "[helper]"
        echo 'listen = "0.0.0.0:7700"'
        echo "slots = $slots"
        echo "coordinator = \"$join\""
        [ -z "$address" ] || echo "advertise = \"$address:7700\""
        tls_line
    } >>"$config"
fi
if [ "$firewall" = yes ]; then
    for port in $ports; do ufw allow "$port/tcp" >/dev/null; done
fi
systemctl daemon-reload
echo "installed corefarm to $prefix"

# 3. Start, and check that it works.
if [ "$start" = no ]; then
    for name in $services; do
        echo "start it with: sudo systemctl enable --now $prefix/systemd/$name.service"
    done
else
    for name in $services; do
        systemctl enable --quiet "$prefix/systemd/$name.service"
        systemctl restart "$name.service"
    done
    sleep 2
    for name in $services; do
        if ! systemctl is-active --quiet "$name.service"; then
            journalctl -u "$name.service" -n 15 --no-pager -o cat >&2 || true
            die "$name does not run, see the log above"
        fi
        echo "$name is running"
    done
    if [ "$helper" = yes ]; then
        pid=$(systemctl show -p MainPID --value corefarm-helper.service)
        tries=0
        until journalctl "_PID=$pid" --no-pager -o cat 2>/dev/null | grep -q "registered with coordinator"; do
            tries=$((tries + 1))
            if [ "$tries" -gt 15 ]; then
                journalctl "_PID=$pid" -n 15 --no-pager -o cat >&2 || true
                die "the helper can't reach its coordinator, see the log above; check [helper] in $config and the firewall"
            fi
            sleep 1
        done
        echo "the helper is registered with its coordinator"
    fi
fi

echo
[ "$firewall" = yes ] || echo "If there is a firewall, open TCP port(s)$ports."
if [ "$coordinator" = yes ]; then
    echo "Web UI: ssh -L 7680:127.0.0.1:7680 $address, then open http://127.0.0.1:7680/"
fi
if [ -n "$helper_code" ]; then
    echo
    echo "More helpers: run setup there and paste this join code (valid for 24 hours):"
    echo "  $helper_code"
fi
if [ -n "$user_code" ]; then
    echo
    echo "Developer machine of $user: install corefarm there and run (once, within 24 hours):"
    echo "  corefarm init --join $user_code"
fi
if [ "$coordinator" = yes ] && [ -f "$prefix/ca/ca.key" ]; then
    echo
    echo "New codes: sudo $prefix/corefarm certs invite --helper-machine   (or --name DEVELOPER)"
    echo "Codes are secret, like passwords."
fi
if [ "$certs" = new ]; then
    echo "$prefix/ca/ca.key signs new certificates: make a backup and keep it secret."
fi
