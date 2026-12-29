#!/bin/sh
# Prints the version of this source tree. It comes from the git tags:
#
#   packaging/version.sh [NUMBER [COMMIT]]
#
#   on the tag v0.2.0          0.2.0
#   after v0.2.0               0.2.1-dev.NUMBER.gCOMMIT
#   after v0.3.0-rc.1          0.3.0-rc.1.dev.NUMBER.gCOMMIT
#   no tag yet                 0.1.0-dev.NUMBER.gCOMMIT
#
# So a later build always has a higher version, and helpers install it.
# NUMBER: the number of the CI run. Default: the commits since the tag.
set -eu
cd "$(dirname "$0")/.."

tags='v[0-9]*.[0-9]*.[0-9]*'
if tag=$(git describe --tags --exact-match --match "$tags" 2>/dev/null); then
    echo "${tag#v}"
    exit
fi
commit=${2:-$(git rev-parse HEAD)}
if tag=$(git describe --tags --abbrev=0 --match "$tags" 2>/dev/null); then
    number=${1:-$(git rev-list --count "$tag..HEAD")}
    last=${tag#v}
    case $last in
        *-*) next=$last.dev ;;
        *) next=${last%.*}.$((${last##*.} + 1))-dev ;;
    esac
else
    number=${1:-$(git rev-list --count HEAD)}
    next=0.1.0-dev
fi
echo "$next.$number.g$(printf %.7s "$commit")"
