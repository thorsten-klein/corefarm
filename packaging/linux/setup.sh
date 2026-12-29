#!/bin/sh
# shellcheck disable=SC3043 # `local`: not POSIX, but in dash, bash and busybox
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
  --initiator USER, --no-initiator  send the builds of this user to the farm?
                     (default: the user who runs this with sudo)
  --prefix DIR       where to install (default: /opt/corefarm)
  --address HOST     name or IP under which other machines reach this one
                     (default: this machine's main IP)
  --join CODE        join code from the coordinator: gives its address and the certificates.
                     Or just HOST:PORT, with --tls or --no-tls
  --password-file FILE              file with the password (first line).
                     Coordinator: login of the web UI, as user admin; the UI is then open to
                     the network. Without a password, only this machine can open it.
                     Helper with --join HOST:PORT: gets the certificates with this password
  --slots N          jobs the helper runs at once (default: number of CPUs)
  --tls DIR          use existing certificates: ca.pem, helper.pem and helper.key in DIR
  --new-certs        create new certificates (default with --coordinator)
  --no-tls           no certificates: anyone on the network can run jobs here
  --user NAME        create a join code for a developer machine
  --no-user          don't create one
  --firewall, --no-firewall         open the ports in ufw?
  --no-start         install only, don't enable or start the services
  -y, --yes          don't ask, use the defaults
  --upgrade          replace the programs of the installation in --prefix; keep its services,
                     settings and certificates. Used by: corefarm upgrade FILE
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
users_file=
coordinator=
helper=
address=
join=
slots=
tls=
code=
certs= # path, code, password, new, none or keep
password=
user=
want_user=
initiator= # a user, or - for none
firewall=
start=yes
uninstall=no
upgrade=no
interactive=no
[ ! -t 0 ] || interactive=yes

while [ $# -gt 0 ]; do
    case $1 in
        --prefix | --address | --join | --slots | --tls | --user | --initiator | --password-file)
            [ -n "${2:-}" ] || die "$1 needs a value"
            case $1 in
                --prefix) prefix=${2%/} ;;
                --address) address=$2 ;;
                --join) join=$2 ;;
                --slots) slots=$2 ;;
                --tls) tls=$2 certs=path ;;
                --user) user=$2 want_user=yes ;;
                --initiator) initiator=$2 ;;
                --password-file)
                    [ -r "$2" ] || die "can't read $2"
                    password=$(head -n 1 "$2" | tr -d '\r')
                    [ -n "$password" ] || die "$2 is empty"
                    ;;
                *) die "unknown option: $1" ;;
            esac
            shift
            ;;
        --coordinator) coordinator=yes ;;
        --no-coordinator) coordinator=no ;;
        --helper) helper=yes ;;
        --no-helper) helper=no ;;
        --no-initiator) initiator=- ;;
        --new-certs) certs=new ;;
        --no-tls) certs=none ;;
        --no-user) want_user=no ;;
        --firewall) firewall=yes ;;
        --no-firewall) firewall=no ;;
        --no-start) start=no ;;
        -y | --yes) interactive=no ;;
        --uninstall) uninstall=yes ;;
        --upgrade) upgrade=yes ;;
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
# Address of the coordinator, or a join code: HOST:PORT/SECRET-PIN.
ok_join() {
    local text="$1"
    if printf '%s\n' "$text" | grep -Eqx '[A-Za-z0-9._:-]+:[0-9]+(/[0-9a-f]{32}-[0-9a-f]{32})?'; then
        return 0
    fi
    echo "must be a complete join code, or HOST:PORT like buildbox1:7690"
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
    local name="$1"
    [ "$name" = "-" ] || ok_user "$name"
}
ok_account_or_none() {
    local name="$1"
    [ "$name" = "-" ] || getent passwd "$name" >/dev/null || { echo "there is no such user"; return 1; }
}
ok_tls() {
    local dir="$1"
    for f in ca.pem helper.pem helper.key; do
        [ -f "$dir/$f" ] || { echo "$dir/$f is missing"; return 1; }
    done
}
ok_tls_or_new() {
    local dir="$1"
    [ "$dir" = new ] || ok_tls "$dir"
}
ok_password() {
    local text="$1"
    [ "${#text}" -ge 8 ] || { echo "must have at least 8 characters"; return 1; }
}
# check OPTION VALUE CHECK: for values given as options.
check() {
    local option="$1" value="$2" checker="$3" why=""
    [ -z "$value" ] || why=$("$checker" "$value") || die "$option $value: $why"
}

# ask VAR QUESTION DEFAULT CHECK: only when VAR is empty.
ask() {
    local var="$1" question="$2" preset="$3" checker="$4" answer="" why=""
    eval "answer=\$$var"
    [ -z "$answer" ] || return 0
    while :; do
        answer=$preset
        if [ "$interactive" = yes ]; then
            printf '%s%s: ' "$question" "${preset:+ [$preset]}"
            read -r answer || die "aborted"
            [ -n "$answer" ] || answer=$preset
        fi
        if why=$("$checker" "$answer"); then break; fi
        [ "$interactive" = yes ] || die "$question: $why (see --help)"
        echo "  $why"
    done
    eval "$var=\$answer"
}
ok_yes_no() {
    local text="$1"
    case $text in
        yes | no | y | n | Y | N) return 0 ;;
        *) echo "please answer yes or no" ;;
    esac
    return 1
}
ask_yes_no() {
    local target="$1" text="$2" suggestion="$3"
    ask "$target" "$text" "$suggestion" ok_yes_no
    eval "case \$$target in [yY]*) $target=yes ;; *) $target=no ;; esac"
}
# read_hidden QUESTION: prints the answer, which is not shown while typing.
read_hidden() (
    local question="$1"
    local line=""
    trap 'stty echo; exit 1' INT TERM
    stty -echo
    printf '%s: ' "$question" >&2
    read -r line || true
    stty echo
    echo >&2
    printf '%s\n' "$line"
)

[ "$upgrade" = yes ] || check --prefix "$prefix" ok_prefix
check --address "$address" ok_host
check --join "$join" ok_join
check --slots "$slots" ok_slots
check --tls "$tls" ok_tls
check --user "$user" ok_user
check --initiator "$initiator" ok_account_or_none
[ "$upgrade" = yes ] || command -v systemctl >/dev/null 2>&1 || die "needs systemd"

units_dir=/etc/systemd/system
# ours NAME: is the service installed from $prefix?
ours() {
    local unit="$1.service"
    [ "$(readlink "$units_dir/$unit")" = "$prefix/systemd/$unit" ]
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

# The archive for all systems has one package for each.
packages=
docs=$src/docs
version=
[ ! -f "$src/VERSION" ] || version=$(cat "$src/VERSION")
machine=$(uname -m)-unknown-linux-musl
temp_dirs=
trap 'rm -rf $temp_dirs' EXIT # no spaces in names of mktemp
if [ -d "$src/packages" ]; then
    packages=$src/packages
    package=
    for f in "$packages"/corefarm-*"$machine.tar.gz"; do
        [ ! -f "$f" ] || package=$f
    done
    [ -n "$package" ] || die "there is no package for this machine ($(uname -m))"
    temp_dirs=$(mktemp -d)
    tar xzf "$package" -C "$temp_dirs"
    package=${package##*/}
    src=$temp_dirs/${package%.tar.gz}
fi
binaries="corefarm corefarmd corefarm-helper corefarm-coordinator"
for f in $binaries systemd/corefarm-helper.service systemd/corefarm-coordinator.service; do
    [ -f "$src/$f" ] || die "$src/$f is missing; run setup.sh from the unpacked archive"
done

# put MODE OWNER SOURCE DEST: replaces DEST by rename, so running programs
# keep their file and SOURCE may be DEST.
put() {
    local mode="$1" owner="$2" from="$3" to="$4"
    install -m "$mode" -o "$owner" "$from" "$to.new"
    mv -f "$to.new" "$to"
}
version_of() {
    local dir="$1"
    if [ -f "$dir/VERSION" ]; then cat "$dir/VERSION"; else "$dir/corefarm" --version | sed 's/.* //'; fi
}
version=${version:-$(version_of "$src")}
old_version=
if [ "$upgrade" = yes ]; then
    interactive=no
    want_user=no
    initiator=-
    prefix=${prefix:-/opt/corefarm}
    [ -x "$prefix/corefarm" ] || die "there is no corefarm in $prefix"
    old_version=$(version_of "$prefix")
fi
if [ "$upgrade" = yes ] && ! ours corefarm-coordinator && ! ours corefarm-helper; then
    # Only programs: an initiator, or services with units of their own.
    owner=$(stat -c %u "$prefix/corefarm")
    for f in $binaries; do
        [ ! -f "$prefix/$f" ] || put 0755 "$owner" "$src/$f" "$prefix/$f"
    done
    echo "$version" >"$prefix/VERSION"
    chown "$owner" "$prefix/VERSION"
    chmod 0644 "$prefix/VERSION"
    for name in corefarm-coordinator corefarm-helper; do
        if grep -qs "^ExecStart=$prefix/$name" "$units_dir/$name.service"; then
            systemctl try-restart "$name.service"
        fi
    done
    echo "upgraded corefarm in $prefix: $old_version -> $version"
    exit 0
fi

# 1. Ask for everything first; nothing is changed until all answers are there.
ask prefix "Install directory" /opt/corefarm ok_prefix
config=$prefix/config.toml
has_section() {
    local section="$1"
    [ -f "$config" ] && grep -q "^[[:space:]]*\[$section\]" "$config"
}
# setting KEY: a string from [coordinator] in the config.
setting() {
    local key="$1"
    [ ! -f "$config" ] || sed -n "/^[[:space:]]*\[coordinator\]/,/^[[:space:]]*\[/s/^[[:space:]]*${key}[[:space:]]*=[[:space:]]*[\"']\([^\"']*\)[\"'].*/\1/p" "$config"
}
installed() {
    local service="$1"
    if ours "$service"; then echo yes; else echo no; fi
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
    # Keep the name that was chosen before.
    ip=$(setting advertise)
    ip=${ip%:*}
    [ -n "$ip" ] || ip=$(ip -4 route get 192.0.2.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p') || ip=
    ask address "Name or IP under which other machines reach this one" "$ip" ok_host

    users_file=$(setting users)
    if [ -z "$password$users_file" ] && [ "$interactive" = yes ]; then
        echo "The web UI can have a password. Then the whole network can open it, and helpers can join with it."
        while :; do
            password=$(read_hidden "Web UI password (empty: none, only this machine can open the web UI)")
            [ -n "$password" ] || break
            if ! why=$(ok_password "$password"); then
                echo "  $why"
            elif [ "$(read_hidden "Password again")" = "$password" ]; then
                break
            else
                echo "  not the same"
            fi
        done
    fi
    [ -z "$password" ] || why=$(ok_password "$password") || die "the password $why"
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
        # Over 127.0.0.1 the coordinator does not see our real address, so the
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
    if [ -n "$password" ] && [ "$coordinator" = no ] && [ -n "$join" ]; then
        certs=password
    elif [ -f "$prefix/tls/helper.key" ]; then
        certs=keep
    elif [ -f "$config" ] && ! grep -q '^[[:space:]]*tls' "$config"; then
        certs=none # set up with --no-tls before
    elif [ "$coordinator" = yes ]; then
        ask tls "Certificates: 'new' to create them, or the directory of existing ones" new ok_tls_or_new
        certs=path
        [ "$tls" != new ] || certs=new
    else
        [ "$interactive" = no ] ||
            password=$(read_hidden "Web UI password of the coordinator (empty: use existing certificates)")
        if [ -n "$password" ]; then
            certs=password
        else
            ask tls "Directory with ca.pem, helper.pem and helper.key" "" ok_tls
            certs=path
        fi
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
    [ "$user" != "-" ] || user=
fi

# How an initiator joins: with the code, with one from the CA here, or without certificates.
can_initiate=no
if [ "$start" = yes ]; then
    case $certs in
        code | none | new) can_initiate=yes ;;
        *) [ "$coordinator" = no ] || [ ! -f "$prefix/ca/ca.key" ] || can_initiate=yes ;;
    esac
fi
if [ "$can_initiate" = no ]; then
    [ -z "$initiator" ] || [ "$initiator" = "-" ] || die "--initiator needs a join code, or the coordinator with its CA"
    initiator=-
elif [ -z "$initiator" ]; then
    default=${SUDO_USER:--}
    ask initiator "Send the builds of this user to the farm (- for none)" "$default" ok_account_or_none
fi

ports=
[ "$coordinator" = no ] || ports="$ports 7690"
ui=$(setting ui)
if [ "$coordinator" = yes ] && [ -n "$password$users_file" ]; then
    # A login makes it safe to open the UI; an address of your own is kept.
    [ -z "$password" ] || case $ui in
        '' | 127.0.0.1:7680) ui=0.0.0.0:7680 ;;
        *) ;;
    esac
    [ "$ui" != 0.0.0.0:7680 ] || ports="$ports 7680"
fi
[ "$helper" = no ] || ports="$ports 7700"
if command -v ufw >/dev/null 2>&1 && LC_ALL=C ufw status 2>/dev/null | grep -q '^Status: active'; then
    default=no
    [ "$interactive" = no ] || default=yes
    ask_yes_no firewall "Open TCP port(s)$ports in ufw? (yes/no)" "$default"
else
    firewall=none
fi

# 2. Install.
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
echo "$version" >"$prefix/VERSION"
chmod 0644 "$prefix/VERSION"

if [ "$certs" = new ]; then
    install -d -o root -g root -m 0700 "$prefix/ca"
    "$prefix/corefarm" certs init "$prefix/ca" >/dev/null
    tls=$prefix/ca
fi
if [ "$certs" = code ] || [ "$certs" = password ]; then
    tls=$(mktemp -d)
    temp_dirs="$temp_dirs $tls"
fi
if [ "$certs" = password ]; then
    printf '%s\n' "$password" | "$prefix/corefarm" certs join "$join" --password-file - --out "$tls" >/dev/null ||
        die "can't join with this password"
fi
if [ "$certs" = code ]; then
    "$prefix/corefarm" certs join "$code" --role helper --out "$tls" >/dev/null || die "can't join with this code"
fi
if [ "$certs" = new ] || [ "$certs" = path ] || [ "$certs" = code ] || [ "$certs" = password ]; then
    for f in ca.pem helper.pem helper.key revoked.txt; do
        [ ! -f "$tls/$f" ] || put 0600 corefarm "$tls/$f" "$prefix/tls/$f"
    done
fi
# What `corefarm certs invite` needs to know, now and later.
if [ "$coordinator" = yes ] && [ -d "$prefix/ca" ]; then
    {
        echo "coordinator = \"$address:7690\""
        echo "join_dir = \"$prefix/state/join\""
        [ "$ui" != 0.0.0.0:7680 ] || echo "web = \"http://$address:7680\"" # NOSONAR: the web UI has no HTTPS
    } >"$prefix/ca/invite.toml"
fi
# For the join codes of the web UI: one certificate for all initiators added there.
# The service can hand it out, but can't make others: only root reads the CA key.
bundle=$prefix/tls/initiator
if [ "$coordinator" = yes ] && [ -f "$prefix/ca/ca.key" ] && ! grep -qsF "\"$address:7690\"" "$bundle/config.toml"; then
    rm -rf "$bundle"
    "$prefix/corefarm" certs bundle --ca "$prefix/ca" --name web-ui --coordinator "$address:7690" -o "$bundle" >/dev/null
    chown -R corefarm:corefarm "$bundle"
    chmod 0700 "$bundle"
fi
# invite OPTION...: prints a join code.
invite() {
    "$prefix/corefarm" certs invite --ca "$prefix/ca" "$@"
}
helper_code=
user_code=
if [ "$certs" = new ]; then helper_code=$(invite --helper-machine); fi
if [ -n "$user" ]; then user_code=$(invite --name "$user"); fi

if [ "$coordinator" = yes ] && [ -d "$docs" ]; then
    # Served by the web UI.
    rm -rf "$prefix/docs.new"
    cp -R "$docs" "$prefix/docs.new"
    chown -R root:root "$prefix/docs.new"
    chmod -R u=rwX,go=rX "$prefix/docs.new"
    rm -rf "$prefix/docs"
    mv "$prefix/docs.new" "$prefix/docs"
fi

# Packages for the "Add a machine" dialog of the web UI: all, or this one again.
downloads=$prefix/state/downloads
# offer FILE TARGET: puts a package there, instead of older ones for TARGET.
offer() {
    local file="$1" target="$2" old=""
    put 0644 root "$file" "$downloads/${file##*/}"
    for old in "$downloads"/corefarm-*"$target"; do
        [ "$old" = "$downloads/${file##*/}" ] || rm -f "$old"
    done
}
if [ "$coordinator" = yes ] && [ -n "$packages" ]; then
    install -d -o root -g root -m 0755 "$downloads"
    for target in x86_64-unknown-linux-musl.tar.gz aarch64-unknown-linux-musl.tar.gz x86_64-pc-windows-msvc.zip; do
        for f in "$packages"/corefarm-*"$target"; do
            [ ! -f "$f" ] || offer "$f" "$target"
        done
    done
elif [ "$coordinator" = yes ]; then
    name=corefarm-$version-$machine
    pack=$downloads/.new
    install -d -o root -g root -m 0755 "$downloads" "$pack/$name/systemd"
    for f in $binaries setup.sh README.md VERSION config.toml.example systemd/corefarmd.service \
        systemd/corefarm-helper.service systemd/corefarm-coordinator.service; do
        [ ! -f "$src/$f" ] || cp "$src/$f" "$pack/$name/$f"
    done
    tar czf "$pack/$name.tar.gz" -C "$pack" "$name"
    offer "$pack/$name.tar.gz" "$machine.tar.gz"
    rm -rf "$pack"
fi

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
        [ -z "$address" ] || echo "advertise = \"$address:7690\""
        tls_line
    } >>"$config"
fi
if [ "$coordinator" = yes ] && [ -n "$password" ]; then
    # In the state directory, so that the web UI can change the password.
    users_file=${users_file:-$prefix/state/users.toml}
    printf '%s\n' "$password" | "$prefix/corefarm-coordinator" set-password "$users_file" admin >/dev/null 2>&1 ||
        die "can't set the password in $users_file"
    awk -v ui="$ui" -v users="$users_file" '
        /^[[:space:]]*\[/ { inside = /^[[:space:]]*\[coordinator\]/ }
        inside && /^[[:space:]]*(ui|users)[[:space:]]*=/ { next }
        { print }
        inside && /^[[:space:]]*\[/ { print "ui = \"" ui "\""; print "users = \"" users "\"" }
    ' "$config" >"$config.new"
    chmod 0644 "$config.new"
    mv -f "$config.new" "$config"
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
if [ "$upgrade" = yes ]; then
    echo "upgraded corefarm in $prefix: $old_version -> $version"
else
    echo "installed corefarm $version to $prefix"
fi

# Waits until the log of the helper ($pid) has the text $1, for up to $2 seconds. Else it stops with the error $3.
wait_for_helper() {
    text=$1
    seconds=$2
    problem=$3
    tries=0
    until journalctl "_PID=$pid" --no-pager -o cat 2>/dev/null | grep -q "$text"; do
        tries=$((tries + 1))
        if [ "$(systemctl show -p MainPID --value corefarm-helper.service)" != "$pid" ]; then
            journalctl "_PID=$pid" -n 15 --no-pager -o cat >&2 || true
            die "corefarm-helper stopped, see the log above"
        fi
        if [ "$tries" -gt "$seconds" ]; then
            journalctl "_PID=$pid" -n 15 --no-pager -o cat >&2 || true
            die "$problem"
        fi
        sleep 1
    done
}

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
        # It first looks at all compilers. That can take a while on a slow disk.
        wait_for_helper "listening on" 90 "the helper did not start in time"
        wait_for_helper "registered with coordinator" 15 \
            "the helper can't reach its coordinator, see the log above; check [helper] in $config and the firewall"
        echo "the helper is registered with its coordinator"
    fi
fi

[ "$upgrade" = no ] || exit 0
# The builds of this user go to the farm, too. Last, as it needs the coordinator.
if [ "$initiator" != "-" ]; then
    how=--join
    from=$code
    if [ "$certs" = none ]; then
        how=--coordinator
        from=${join:-$address:7690}
    elif [ "$coordinator" = yes ]; then
        from=$(invite --name "$initiator" --initiator-only)
    fi
    uid=$(id -u "$initiator")
    # With this directory, corefarmd uses the same socket as in a login.
    runtime=
    [ ! -d "/run/user/$uid" ] || runtime=XDG_RUNTIME_DIR=/run/user/$uid
    echo
    if (cd / && runuser -u "$initiator" -- env -u XDG_CONFIG_HOME -u COREFARM_CONFIG ${runtime:+"$runtime"} \
        HOME="$(getent passwd "$initiator" | cut -d: -f6)" USER="$initiator" \
        "$prefix/corefarm" init --yes --keep "$how" "$from"); then
        echo "the builds of $initiator use the farm"
    else
        echo "note: the builds of $initiator don't use the farm yet, see above" >&2
    fi
fi
echo
[ "$firewall" = yes ] || echo "If there is a firewall, open TCP port(s)$ports."
if [ "$coordinator" = yes ] && [ "$ui" = 0.0.0.0:7680 ]; then
    # The web UI has no HTTPS. That is said here and in the documentation.
    echo "Web UI: http://$address:7680/ ${password:+(user: admin)}" # NOSONAR
    echo "It is not encrypted. In a network you don't trust, use: ssh -L 7680:127.0.0.1:7680 $address"
elif [ "$coordinator" = yes ]; then
    echo "Web UI: ssh -L 7680:127.0.0.1:7680 $address, then open http://127.0.0.1:7680/"
fi
if [ -n "$helper_code" ]; then
    echo
    echo "More helpers: run setup there and paste this join code (valid for 24 hours):"
    echo "  $helper_code"
fi
if [ -n "$user_code" ]; then
    echo
    echo "Machine of $user, as helper and initiator (once, within 24 hours):"
    if [ "$ui" = 0.0.0.0:7680 ]; then
        echo "  curl -fsS http://$address:7680/install.sh | sh -s $user_code" # NOSONAR
    else
        echo "  run setup there and paste $user_code, then: corefarm init --join $user_code"
    fi
fi
if [ "$coordinator" = yes ] && [ -f "$prefix/ca/ca.key" ]; then
    echo
    echo "New codes: sudo $prefix/corefarm certs invite --helper-machine   (or --name DEVELOPER)"
    echo "Codes are secret, like passwords."
fi
if [ "$certs" = new ]; then
    echo "$prefix/ca/ca.key signs new certificates: make a backup and keep it secret."
fi
