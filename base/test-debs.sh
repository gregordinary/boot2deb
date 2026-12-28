#!/bin/sh
set -eu
# Exercise the staged-package first-boot hook against stubbed dpkg and apt.
#
# The property under test is that the hook never costs the user the package it was
# asked to install, and never claims an install that did not happen. The stubs keep a
# small dpkg database, one file per package, and an apt whose only repair is to remove
# the package unless its lists have been fetched and removal is forbidden.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh base/test-debs.sh

hook=base/overlay/etc/boot2deb/first-boot.d/20-debs
[ -r "$hook" ] || { echo "run me from the boot2deb root" >&2; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
stubs="$work/stubs"
debs="$work/debs"
db="$work/db"
calls="$work/calls"
mkdir -p "$stubs"
printf 'Types: deb\nURIs: http://archive.example/debian\n' > "$work/a.sources"

sed -e "s|^dir=/var/lib/boot2deb/firstboot-debs$|dir=$debs|" \
    -e "s|/etc/apt/sources.list.d/\*.sources|$work/a.sources|" "$hook" > "$work/hook"
grep -q "^dir=$debs$" "$work/hook" && grep -q "$work/a.sources" "$work/hook" \
    || { echo "the hook's dir= or sources line moved; update the rewrite above" >&2; exit 2; }

# A staged package is a file holding "name:arch version". dpkg -i unpacks each and
# configures it unless STUB_DEPS says a dependency is missing.
cat > "$stubs/dpkg" <<'S'
#!/bin/sh
echo "dpkg $*" >> "$STUB_CALLS"
systemctl restart ssh.service
shift 2
for deb; do
    read -r name version < "$deb"
    if [ -n "$STUB_DEPS" ]; then state=unpacked; else state=installed; fi
    echo "$state $version" > "$STUB_DB/$name"
done
[ -z "$STUB_DEPS" ]
S
cat > "$stubs/dpkg-deb" <<'S'
#!/bin/sh
for last; do :; done
exec cat "$last"
S
cat > "$stubs/dpkg-query" <<'S'
#!/bin/sh
for last; do :; done
[ -e "$STUB_DB/$last" ] || { echo "dpkg-query: no packages found matching $last" >&2; exit 1; }
exec cat "$STUB_DB/$last"
S
cat > "$stubs/apt-get" <<'S'
#!/bin/sh
echo "apt-get $*" >> "$STUB_CALLS"
case " $* " in
    *" update "*)
        [ -z "$STUB_UPDATE_FAILS" ] || exit 100
        : > "$STUB_DB/.lists" ;;
    *" -f install "*)
        systemctl restart ssh.service
        if [ -e "$STUB_DB/.lists" ] && [ -z "$STUB_UNRESOLVABLE" ]; then
            for f in "$STUB_DB"/*; do sed -i 's/^unpacked/installed/' "$f"; done
        else
            case " $* " in *" --no-remove "*)
                echo "E: Packages need to be removed but remove is disabled." >&2; exit 100 ;;
            esac
            rm -f "$STUB_DB"/*
        fi ;;
esac
S
cat > "$stubs/systemctl" <<'S'
#!/bin/sh
echo "systemctl $*" >> "$STUB_CALLS"
S
printf '#!/bin/sh\n[ -z "$STUB_OFFLINE" ]\n' > "$stubs/getent"
chmod +x "$stubs"/*

fails=0
# run [STUB_X=y ...]
run() {
    rm -rf "$debs" "$db"
    mkdir -p "$debs" "$db"
    echo "app:arm64 1.2-1" > "$debs/app.deb"
    echo "data:all 3.0" > "$debs/data.deb"
    : > "$calls"
    rc=0
    (
        export STUB_CALLS="$calls" STUB_DB="$db" STUB_DEPS='' STUB_OFFLINE='' \
            STUB_UPDATE_FAILS='' STUB_UNRESOLVABLE=''
        for kv; do export "$kv"; done
        PATH="$stubs:$PATH" sh "$work/hook" > "$work/out" 2>&1
    ) || rc=$?
}
check() {
    what="$1"; shift
    if [ "$rc" -eq 0 ] && "$@"; then
        echo "ok    $what"
    else
        echo "FAIL  $what (exit $rc)"
        sed 's/^/        log: /' "$work/out"
        fails=$((fails + 1))
    fi
}
state()      { [ "$(cat "$db/$1" 2>/dev/null)" = "$2" ]; }
logged()     { grep -qF -e "$1" "$work/out"; }
not_logged() { ! grep -qF -e "$1" "$work/out"; }
not_called() { ! grep -qF -e "$1" "$calls"; }

run
check "installs packages that need nothing" state app:arm64 "installed 1.2-1"
check "  ...and says so" logged "installed 2 staged package(s)"
check "  ...without apt" not_called "apt-get"
check "  ...and no package script waits on systemctl" \
    [ "$(grep -c '^systemctl --no-block restart ssh.service$' "$calls")" -eq 1 ]

run STUB_DEPS=yes
check "fetches a missing dependency" state app:arm64 "installed 1.2-1"
check "  ...after refreshing the package lists" \
    [ "$(grep -m1 '^apt-get' "$calls")" = "apt-get update" ]
check "  ...and says so" logged "2 staged package(s) installed"
check "  ...and apt's package scripts do not wait on systemctl either" \
    not_called "systemctl restart"

run STUB_DEPS=yes STUB_UNRESOLVABLE=yes
check "a dependency apt cannot find does not remove the package" state app:arm64 "unpacked 1.2-1"
check "  ...is not claimed" not_logged "staged package(s) installed"
check "  ...and is reported" logged "could not finish installing"

run STUB_DEPS=yes STUB_UPDATE_FAILS=yes
check "lists that cannot be fetched do not cost the package" state app:arm64 "unpacked 1.2-1"
check "  ...and nothing is repaired against empty lists" not_called "install -y"

run STUB_DEPS=yes STUB_OFFLINE=yes
check "offline, the package is kept" state app:arm64 "unpacked 1.2-1"
check "  ...apt is not run" not_called "apt-get"
check "  ...and the advice cannot remove it" \
    logged "apt-get update && apt-get -f install --no-remove"

# dpkg exits 0 for a package it leaves at another version than the staged one.
sed -i 's|^\[ -z "$STUB_DEPS" \]$|echo "installed 1.0" > "$STUB_DB/app:arm64"|' "$stubs/dpkg"
run STUB_OFFLINE=yes
check "a package at another version is not reported as installed" logged "app is not installed"

if [ "$fails" -eq 0 ]; then
    echo "all cases passed"
else
    echo "$fails check(s) failed" >&2
    exit 1
fi
