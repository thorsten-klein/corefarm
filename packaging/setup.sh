#!/bin/sh
# Sets up corefarm services from the unpacked Linux or macOS archive, all in one
# directory (default: /opt/corefarm). Asks for what it needs; every answer can
# also be given as an option. Run it again to upgrade.
#
#   ./setup.sh
#
# Outside that directory it only adds a service user, the systemd links or
# launchd files and, if wanted, firewall rules. Join files go to the current
# directory. On Windows, use setup.cmd.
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
  --join HOST:PORT   coordinator of the helper (default with --coordinator: this machine)
  --slots N          jobs the helper runs at once (default: number of CPUs)
  --tls PATH         use existing certificates: a directory with ca.pem, helper.pem
                     and helper.key, or the helper-certs.tar of the coordinator
  --new-certs        create new certificates (default with --coordinator)
  --no-tls           no certificates: anyone on the network can run jobs here
  --user NAME        create the join file NAME.tar for a developer machine
  --no-user          don't create one
  --firewall, --no-firewall         open the firewall (ufw, macOS)?
  --no-start         install only, don't enable or start the services
  -y, --yes          don't ask, use the defaults
  --uninstall        stop the services and remove them from the system
  -h, --help         show this help

An existing config.toml and existing certificates are kept.
EOT
}

die() {
    echo "setup.sh: $*" >&2
    exit 1
}

os=$(uname -s)
case $os in
    Linux) svc_user=corefarm ;;
    Darwin) svc_user=_corefarm ;;
    *) die "$os is not supported (on Windows, run setup.cmd)" ;;
esac
src=$(cd "$(dirname "$0")" && pwd)
for arg in "$@"; do
    case $arg in -h | --help)
        usage
        exit 0
        ;;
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
certs= # path, new, none or keep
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
        /home/* | /root/* | /Users/* | /tmp/* | /private/* | /run/*) echo "the services can't run from there" ;;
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
ok_join() {
    case $1 in
        *[!A-Za-z0-9.:_-]* | :* | *:) ;;
        *:*[!0-9]*) ;;
        *:*) return 0 ;;
    esac
    echo "must be HOST:PORT, like buildbox1:7690"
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
        '' | [.-]* | *[!A-Za-z0-9._-]* | helper-certs) echo "only letters, digits and . _ - are allowed" ;;
        *) [ -e "$1.tar" ] || return 0
            echo "$PWD/$1.tar exists already" ;;
    esac
    return 1
}
ok_user_or_none() {
    [ "$1" = - ] || ok_user "$1"
}
ok_tls() {
    if [ -d "$1" ]; then
        for f in ca.pem helper.pem helper.key; do
            [ -f "$1/$f" ] || { echo "$1/$f is missing"; return 1; }
        done
    elif [ ! -f "$1" ] || ! tar tf "$1" ca.pem helper.pem helper.key >/dev/null 2>&1; then
        echo "$1 is not a directory or tar file with ca.pem, helper.pem and helper.key"
        return 1
    fi
}
ok_tls_or_new() {
    [ "$1" = new ] || ok_tls "$1"
}
# check OPTION VALUE CHECK: for values given as options.
check() {
    [ -z "$2" ] || why=$("$3" "$2") || die "$1 $2: $why"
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
    esac
    echo "please answer yes or no"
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

# --- What differs between Linux (systemd) and macOS (launchd) ---
# NAME is corefarm-helper or corefarm-coordinator.
#   svc_file NAME      where the system looks for the service
#   ours NAME          is it installed from $prefix?
#   svc_write NAME     writes its definition
#   svc_start NAME     enables and (re)starts it
#   svc_running NAME   is it running?
#   svc_log NAME       its log since svc_start
#   svc_remove NAME    stops and removes it

if [ "$os" = Linux ]; then
    command -v systemctl >/dev/null 2>&1 || die "needs systemd"

    svc_file() { echo "/etc/systemd/system/$1.service"; }
    ours() { [ "$(readlink "$(svc_file "$1")")" = "$prefix/systemd/$1.service" ]; }
    svc_write() {
        install -d -o root -g root -m 0755 "$prefix/systemd"
        unit=$prefix/systemd/$1.service
        sed -e "s#/usr/bin/#$prefix/#g" -e "s#/etc/corefarm/#$prefix/#g" \
            -e "s#/var/lib/corefarm#$prefix/state#g" -e '/^StateDirectory=/d' \
            "$src/systemd/$1.service" >"$unit.new"
        chmod 0644 "$unit.new"
        mv -f "$unit.new" "$unit"
        systemctl daemon-reload
    }
    svc_start() {
        systemctl enable --quiet "$prefix/systemd/$1.service"
        systemctl restart "$1.service"
    }
    svc_running() { systemctl is-active --quiet "$1.service"; }
    svc_log() {
        journalctl "_SYSTEMD_INVOCATION_ID=$(systemctl show -p InvocationID --value "$1.service")" \
            --no-pager -o cat 2>/dev/null
    }
    svc_remove() { systemctl disable --now "$1.service"; }
    main_ip() { ip -4 route get 192.0.2.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p'; }
    create_user() {
        ! getent passwd "$svc_user" >/dev/null 2>&1 || return 0
        nologin=/usr/sbin/nologin
        [ -x "$nologin" ] || nologin=/sbin/nologin
        useradd --system --user-group --home-dir "$prefix/state" --shell "$nologin" \
            --comment "corefarm services" "$svc_user"
    }
    delete_user_cmd="userdel $svc_user"
    firewall_active() {
        command -v ufw >/dev/null 2>&1 && LC_ALL=C ufw status 2>/dev/null | grep -q '^Status: active'
    }
    firewall_open() {
        for port in $ports; do ufw allow "$port/tcp" >/dev/null; done
    }
else
    svc_file() { echo "/Library/LaunchDaemons/dev.corefarm.$1.plist"; }
    ours() { grep -qF "<string>$prefix/$1</string>" "$(svc_file "$1")" 2>/dev/null; }
    svc_write() {
        install -d -o "$svc_user" -g "$svc_user" -m 0750 "$prefix/state/log"
        if [ "$1" = corefarm-helper ]; then
            option=--workdir value=$prefix/state/helper
        else
            option=--state value=$prefix/state/coordinator.json
        fi
        file=$(svc_file "$1")
        cat >"$file.new" <<EOT
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.corefarm.$1</string>
  <key>UserName</key><string>$svc_user</string>
  <key>ProgramArguments</key>
  <array>
    <string>$prefix/$1</string>
    <string>--config</string><string>$prefix/config.toml</string>
    <string>$option</string><string>$value</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>HOME</key><string>$prefix/state</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$prefix/state/log/$1.log</string>
</dict>
</plist>
EOT
        chown root:wheel "$file.new"
        chmod 0644 "$file.new"
        mv -f "$file.new" "$file"
    }
    svc_stop() {
        launchctl bootout "system/dev.corefarm.$1" 2>/dev/null || true
        # bootout returns before the service is gone.
        tries=0
        while launchctl print "system/dev.corefarm.$1" >/dev/null 2>&1 && [ "$tries" -lt 20 ]; do
            tries=$((tries + 1))
            sleep 1
        done
    }
    svc_start() {
        svc_stop "$1"
        # Keep one old log, so svc_log only shows this start.
        log=$prefix/state/log/$1.log
        [ ! -f "$log" ] || mv -f "$log" "$log.old"
        launchctl enable "system/dev.corefarm.$1"
        launchctl bootstrap system "$(svc_file "$1")"
    }
    svc_running() { launchctl print "system/dev.corefarm.$1" 2>/dev/null | grep -q 'state = running'; }
    svc_log() { cat "$prefix/state/log/$1.log" 2>/dev/null; }
    svc_remove() {
        svc_stop "$1"
        rm -f "$(svc_file "$1")"
    }
    main_ip() {
        interface=$(route -n get default 2>/dev/null | sed -n 's/.*interface: //p')
        [ -z "$interface" ] || ipconfig getifaddr "$interface"
    }
    create_user() {
        ! dscl . -read "/Users/$svc_user" >/dev/null 2>&1 || return 0
        # A free id in the range macOS keeps for services.
        id=300
        while dscl . -list /Users UniqueID | grep -q " $id\$" ||
            dscl . -list /Groups PrimaryGroupID | grep -q " $id\$"; do
            id=$((id + 1))
        done
        dscl . -create "/Groups/$svc_user"
        dscl . -create "/Groups/$svc_user" PrimaryGroupID "$id"
        dscl . -create "/Users/$svc_user"
        dscl . -create "/Users/$svc_user" UniqueID "$id"
        dscl . -create "/Users/$svc_user" PrimaryGroupID "$id"
        dscl . -create "/Users/$svc_user" UserShell /usr/bin/false
        dscl . -create "/Users/$svc_user" NFSHomeDirectory "$prefix/state"
        dscl . -create "/Users/$svc_user" RealName "corefarm services"
        dscl . -create "/Users/$svc_user" IsHidden 1
    }
    delete_user_cmd="dscl . -delete /Users/$svc_user && sudo dscl . -delete /Groups/$svc_user"
    # The macOS firewall works per program, not per port.
    fw=/usr/libexec/ApplicationFirewall/socketfilterfw
    firewall_active() { "$fw" --getglobalstate 2>/dev/null | grep -q 'enabled'; }
    firewall_open() {
        for name in $services; do
            "$fw" --add "$prefix/$name" >/dev/null
            "$fw" --unblockapp "$prefix/$name" >/dev/null
        done
    }
fi

if [ "$uninstall" = yes ]; then
    prefix=${prefix:-/opt/corefarm}
    for name in corefarm-helper corefarm-coordinator; do
        ours "$name" || continue
        svc_remove "$name"
        echo "removed $name"
    done
    echo "Files are kept. To delete them: sudo rm -r $prefix && sudo $delete_user_cmd"
    exit 0
fi

binaries="corefarm corefarmd corefarm-helper corefarm-coordinator"
needed=$binaries
[ "$os" != Linux ] || needed="$needed systemd/corefarm-helper.service systemd/corefarm-coordinator.service"
for f in $needed; do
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
    if [ -e "$(svc_file "$name")" ] && ! ours "$name"; then
        die "$(svc_file "$name") belongs to another installation; remove it first"
    fi
done

if [ "$coordinator" = yes ]; then
    ip=$(main_ip) || ip=
    ask address "Name or IP under which other machines reach this one" "$ip" ok_host
fi
if [ "$helper" = yes ]; then
    if has_section helper; then
        [ -z "$join$slots" ] || echo "note: $config already has [helper]; --join and --slots are ignored"
    else
        # Over 127.0.0.1 the coordinator can't see our real address, so the
        # helper must announce it (advertise, below).
        [ "$coordinator" = no ] || join=${join:-127.0.0.1:7690}
        ask join "Coordinator (HOST:PORT)" "" ok_join
        ask slots "Jobs to run at once" "$(getconf _NPROCESSORS_ONLN)" ok_slots
    fi
fi

if [ -z "$certs" ]; then
    if [ -f "$prefix/tls/helper.key" ]; then
        certs=keep
    elif [ -f "$config" ] && ! grep -q '^[[:space:]]*tls' "$config"; then
        certs=none # set up with --no-tls before
    elif [ "$coordinator" = yes ]; then
        ask tls "Certificates: 'new' to create them, or the path of existing ones" new ok_tls_or_new
        certs=path
        [ "$tls" != new ] || certs=new
    else
        ask tls "Path of helper-certs.tar from the coordinator (or a certificate directory)" "" ok_tls
        certs=path
    fi
fi
if [ "$certs" = new ]; then
    [ "$coordinator" = yes ] || die "--new-certs is for the coordinator; use its helper-certs.tar here"
    [ ! -e "$prefix/ca" ] || die "$prefix/ca exists already; leave out --new-certs to keep the certificates"
    [ ! -e helper-certs.tar ] || die "$PWD/helper-certs.tar exists already"
fi

# Join files need the CA key, which only --new-certs leaves on this machine.
if [ "$certs" != new ] && [ ! -f "$prefix/ca/ca.key" ]; then
    [ "$want_user" != yes ] || die "--user needs the CA in $prefix/ca; use: corefarm certs bundle"
    want_user=no
elif [ "$coordinator" = no ]; then
    want_user=no
fi
if [ -z "$want_user" ] && [ "$interactive" = yes ]; then
    default=-
    [ "$certs" != new ] || default=${SUDO_USER:-developer}
    [ ! -e "$default.tar" ] || default=-
    ask user "Create a join file for a developer: name (- for none)" "$default" ok_user_or_none
    [ "$user" != - ] || user=
fi

ports=
[ "$coordinator" = no ] || ports="$ports 7690"
[ "$helper" = no ] || ports="$ports 7700"
if firewall_active; then
    default=no
    [ "$interactive" = no ] || default=yes
    ask_yes_no firewall "Open TCP port(s)$ports in the firewall? (yes/no)" "$default"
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
# give FILE: hands a join file to the user who called sudo.
give() {
    chmod 0600 "$1"
    [ -z "${SUDO_UID:-}" ] || chown "$SUDO_UID:${SUDO_GID:-$SUDO_UID}" "$1"
}

echo
create_user
install -d -o root -g 0 -m 0755 "$prefix"
install -d -o "$svc_user" -g "$svc_user" -m 0750 "$prefix/state" "$prefix/state/helper"
install -d -o "$svc_user" -g "$svc_user" -m 0700 "$prefix/tls"
for f in $binaries; do
    put 0755 root "$src/$f" "$prefix/$f"
    # Downloaded files are quarantined on macOS; the services could not start.
    [ "$os" != Darwin ] || xattr -d com.apple.quarantine "$prefix/$f" 2>/dev/null || true
done

if [ "$certs" = new ]; then
    install -d -o root -g 0 -m 0700 "$prefix/ca"
    "$prefix/corefarm" certs init "$prefix/ca" >/dev/null
    tls=$prefix/ca
    (umask 077 && tar cf helper-certs.tar -C "$prefix/ca" ca.pem helper.pem helper.key)
    give helper-certs.tar
fi
if [ "$certs" = new ] || [ "$certs" = path ]; then
    unpacked=
    if [ -f "$tls" ]; then
        unpacked=$(mktemp -d)
        trap 'rm -rf "$unpacked"' EXIT
        tar xf "$tls" -C "$unpacked" ca.pem helper.pem helper.key
        tls=$unpacked
    fi
    for f in ca.pem helper.pem helper.key revoked.txt; do
        [ ! -f "$tls/$f" ] || put 0600 "$svc_user" "$tls/$f" "$prefix/tls/$f"
    done
fi
if [ -n "$user" ]; then
    (umask 077 && "$prefix/corefarm" certs bundle --ca "$prefix/ca" --name "$user" \
        --coordinator "$address:7690" -o "$user.tar" >/dev/null)
    give "$user.tar"
fi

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
    firewall_open
fi
for name in $services; do svc_write "$name"; done
echo "installed corefarm to $prefix"

# 3. Start, and check that it works.
if [ "$start" = no ]; then
    echo "the services are not started; run setup.sh without --no-start to start them"
else
    for name in $services; do svc_start "$name"; done
    sleep 2
    for name in $services; do
        if ! svc_running "$name"; then
            svc_log "$name" | tail -n 15 >&2
            die "$name does not run, see the log above"
        fi
        echo "$name is running"
    done
    if [ "$helper" = yes ]; then
        tries=0
        until svc_log corefarm-helper | grep -q "registered with coordinator"; do
            tries=$((tries + 1))
            if [ "$tries" -gt 15 ]; then
                svc_log corefarm-helper | tail -n 15 >&2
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
if [ "$certs" = new ]; then
    echo "More helpers: copy $PWD/helper-certs.tar to the machine and run there:"
    echo "  ./setup.sh --no-coordinator --helper --join $address:7690 --tls helper-certs.tar"
    echo "  (Windows: setup.cmd -NoCoordinator -Helper -Join $address:7690 -Tls helper-certs.tar)"
    echo "$prefix/ca/ca.key signs new certificates: make a backup and keep it secret."
fi
if [ -n "$user" ]; then
    echo "Developer machine: copy $PWD/$user.tar there, install corefarm and run:"
    echo "  corefarm init --join $user.tar"
fi
if [ "$certs" = new ] || [ -n "$user" ]; then
    echo "The .tar files hold private keys: delete them when they are copied."
fi
