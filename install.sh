#!/usr/bin/env bash
# Install the OpenShell Firecracker plugin from pre-built release assets.
#
# Needs bash, curl, tar, sha256sum and install. No build toolchain.
#
# Download the install.sh attached to a release (it knows which repository to
# fetch from), read it, then run it:
#
#   sudo ./install.sh --binaries-only      # launcher and driver, under /usr/local
#   ./install.sh --config-only             # your user's systemd units and env file
#
# or both at once, to a prefix you can write:
#
#   ./install.sh --prefix "$HOME/.local"
set -euo pipefail

REPO="mr-miles/openshell-firecracker"                   # stamped with the repository by the release workflow
PLACEHOLDER="@""REPO@"
TAG="latest"
PREFIX="/usr/local"
DO_BINARIES=1
DO_CONFIG=1
DRIVER=1
KERNEL=1
SUBUIDS=1
FIRECRACKER=""                   # version to install, or empty to leave Firecracker alone
RUN_USER=""
DRY_RUN=0
FROM=""                          # local directory of assets, instead of a release
SANDBOX_RUNTIME=""               # the guest openshell-sandbox, or empty to find the installed one
SUPERVISOR_BIN=""                # the host supervisor, or empty to find the installed one
OPENSHELL_TAG=""                 # the OpenShell release to take them from, or empty to follow the gateway
OPENSHELL_REPO="ai-openshell/openshell"

usage() {
    cat <<'EOF'
Usage: install.sh [options]

  --version TAG            plugin release to install (default: latest)
  --prefix DIR           install under DIR/libexec/openshell-firecracker (default: /usr/local)
  --binaries-only          install the executables only (the part that needs root)
  --config-only            install the systemd units and env file only (run as your user)
  --launcher-only          do not install the driver (use when you build it yourself)
  --sandbox-runtime-path FILE
                           the static Linux openshell-sandbox that runs as PID 1 in every guest
                           (default: the one installed beside your OpenShell gateway)
  --supervisor-bin FILE    the host supervisor the driver starts for each sandbox
                           (default: the one installed beside your OpenShell gateway)
                           Both must come from the same OpenShell release as the gateway.
  --openshell-version TAG  the OpenShell release to download them from when they are not given or
                           installed (default: the release your openshell-gateway reports)
  --firecracker VERSION    also download Firecracker (VERSION is a tag such as v1.17.0, or
                           latest) from its GitHub releases and install it as
                           PREFIX/bin/firecracker. Plugin needs 1.16.1 or newer
  --no-kernel              do not install the pre-built guest kernel (you supply your own)
  --no-subuids             do not set up per-VM uids (see below)
  --user NAME              the user who will run the driver (default: the user who ran sudo)

Per-VM uids (on by default with --binaries-only, which needs root): so that a VMM that
escaped its jail holds a uid owning nothing on the host, this gives NAME a range in
/etc/subuid and /etc/subgid if absent, installs the uidmap package (apt only), and
installs a udev rule making /dev/kvm world read/write. That last part lets every local
user use KVM; skip it all with --no-subuids and the plugin runs VMMs as NAME instead.
  --repo OWNER/NAME        GitHub repository to download from (set in release copies)
  --from DIR               install from DIR instead of a release: a directory holding the
                           release assets and a SHA256SUMS covering them (for example the
                           release workflow's artifacts, unzipped into one place, with
                           examples.tar.gz added). --version and --repo are then ignored
  --dry-run                print what would happen; download and change nothing
  -h, --help               this help
EOF
}

die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
say() { printf '%s\n' "$*"; }

# Ubuntu 23.10 and later confine unprivileged user namespaces with AppArmor unless a
# profile allows the program. The launcher's jail needs them.
apparmor_restricts_userns() {
    [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || true)" = 1 ]
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version) TAG="${2:?--version needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
        --binaries-only) DO_CONFIG=0; shift ;;
        --config-only) DO_BINARIES=0; shift ;;
        --launcher-only) DRIVER=0; shift ;;
        --sandbox-runtime-path) SANDBOX_RUNTIME="${2:?--sandbox-runtime-path needs a file}"; shift 2 ;;
        --supervisor-bin) SUPERVISOR_BIN="${2:?--supervisor-bin needs a file}"; shift 2 ;;
        --openshell-version) OPENSHELL_TAG="${2:?--openshell-version needs a tag, e.g. v0.1.14}"; shift 2 ;;
        --firecracker) FIRECRACKER="${2:?--firecracker needs a version, e.g. v1.17.0 or latest}"; shift 2 ;;
        --no-kernel) KERNEL=0; shift ;;
        --no-subuids) SUBUIDS=0; shift ;;
        --user) RUN_USER="${2:?--user needs a value}"; shift 2 ;;
        --repo) REPO="${2:?--repo needs a value}"; shift 2 ;;
        --from) FROM="${2:?--from needs a directory}"; shift 2 ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown option: $1" ;;
    esac
done

[ "$REPO" != "$PLACEHOLDER" ] || die "no repository set: use the install.sh attached to a release, or pass --repo OWNER/NAME"
[[ "$REPO" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || die "invalid --repo: $REPO"
[[ "$TAG" == latest || "$TAG" =~ ^v[0-9][A-Za-z0-9._-]*$ ]] || die "invalid --version: $TAG"
[ -z "$FIRECRACKER" ] || [[ "$FIRECRACKER" == latest || "$FIRECRACKER" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "invalid --firecracker: $FIRECRACKER (use a tag like v1.17.0, or latest)"
[ "$(uname -s)" = Linux ] || die "Linux only"
case "$(uname -m)" in
    x86_64 | amd64) ARCH=x86_64 ;;
    *) die "unsupported architecture $(uname -m): only x86_64 release assets are built" ;;
esac

if [ -n "$FROM" ]; then
    [ -d "$FROM" ] || die "--from: not a directory: $FROM"
    FROM="$(cd "$FROM" && pwd -P)"
    # BASE is a file:// URL for curl, so keep to characters that need no escaping.
    [[ "$FROM" =~ ^[A-Za-z0-9_./+-]+$ ]] || die "--from: use a path without spaces or special characters: $FROM"
    [ "$DRY_RUN" -eq 1 ] || [ -f "$FROM/SHA256SUMS" ] \
        || die "--from: no SHA256SUMS in $FROM (create it with: cd $FROM && sha256sum -- * > SHA256SUMS)"
    BASE="file://$FROM"
elif [ "$TAG" = latest ]; then
    BASE="https://github.com/$REPO/releases/latest/download"
else
    BASE="https://github.com/$REPO/releases/download/$TAG"
fi
LIBEXEC="$PREFIX/libexec/openshell-firecracker"
# The driver and gateway run as a user service. Under sudo, $HOME is root's, so put
# the user's files in the home of the user who will run them, owned by them.
OWNER=""
RUN_HOME="$HOME"
RUN_UID="$(id -u)"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
_run_user="${RUN_USER:-${SUDO_USER:-}}"
if [ "$(id -u)" -eq 0 ] && [ -n "$_run_user" ] && [ "$_run_user" != root ] && id "$_run_user" >/dev/null 2>&1; then
    OWNER="$_run_user"
    _home="$(getent passwd "$_run_user" | cut -d: -f6)"
    [ -n "$_home" ] || die "cannot find the home directory of $_run_user"
    RUN_HOME="$_home"
    RUN_UID="$(id -u "$_run_user")"
    CONFIG_HOME="$_home/.config"
elif [ "$(id -u)" -eq 0 ] && [ "$DO_CONFIG" -eq 1 ]; then
    say "note: running as root with no other user named, so the user service files go to $CONFIG_HOME."
    say "      Pass --user NAME to install them for the user who will run the driver."
fi

LAUNCHER_ASSET="openshell-firecracker-launcher-$ARCH-linux.tar.gz"
# The driver is openshell-driver-firecracker, built on the VM driver vendored in this
# repository (vendor/openshell) from the OpenShell revision named in openshell-commit.txt.
DRIVER_ASSET=""
if [ "$DO_BINARIES" -eq 1 ] && [ "$DRIVER" -eq 1 ]; then
    DRIVER_ASSET="openshell-driver-firecracker-$ARCH-linux.tar.gz"
fi
# The guest kernel is built by the release workflow, so nothing here compiles one.
KERNEL_ASSET=""
if [ "$DO_BINARIES" -eq 1 ] && [ "$KERNEL" -eq 1 ]; then
    KERNEL_ASSET="openshell-firecracker-kernel-$ARCH-linux.tar.gz"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    say "Dry run: nothing is downloaded or changed."
    if [ -n "$FROM" ]; then say "From:     $FROM"; else say "Release:  $REPO ($TAG)"; fi
    if [ "$DO_BINARIES" -eq 1 ]; then
        say "Download: $BASE/$LAUNCHER_ASSET"
        [ -z "$DRIVER_ASSET" ] || say "Download: $BASE/$DRIVER_ASSET"
        [ -z "$KERNEL_ASSET" ] || say "Download: $BASE/$KERNEL_ASSET"
        if [ -n "$FIRECRACKER" ]; then
            say "Download: https://github.com/firecracker-microvm/firecracker/releases ($FIRECRACKER, firecracker-<tag>-$ARCH.tgz, checksum-verified)"
            say "Install:  $PREFIX/bin/firecracker"
        fi
        say "Install:  $LIBEXEC/openshell-firecracker-launcher"
        [ -z "$DRIVER_ASSET" ] || say "Install:  $LIBEXEC/openshell-driver-firecracker"
        [ -z "$KERNEL_ASSET" ] || say "Install:  $LIBEXEC/vmlinux"
        if apparmor_restricts_userns; then
            say "Install:  /etc/apparmor.d/openshell-firecracker-launcher (needs root; this host restricts user namespaces)"
        fi
        if [ "$SUBUIDS" -eq 1 ]; then
            say "Set up:   per-VM uids for ${RUN_USER:-${SUDO_USER:-<use --user>}}: /etc/subuid and /etc/subgid ranges,"
            say "          the uidmap package (apt), and a udev rule making /dev/kvm world read/write"
        fi
    fi
    if [ "$DO_CONFIG" -eq 1 ]; then
        say "Download: $BASE/examples.tar.gz"
        say "Install:  $CONFIG_HOME/systemd/user/openshell-driver-firecracker.service"
        say "Install:  $CONFIG_HOME/systemd/user/openshell-gateway.service.d/firecracker.conf"
        say "Install:  $CONFIG_HOME/openshell/firecracker-driver.env (only if absent)"
    fi
    exit 0
fi

command -v curl >/dev/null || die "curl is required"
command -v sha256sum >/dev/null || die "sha256sum is required"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fetch() { curl -fsSL --retry 3 -o "$TMP/$1" "$BASE/$1" || die "download failed: $BASE/$1"; }

verify() {
    local name="$1" line
    line="$(grep -F -- "  $name" "$TMP/SHA256SUMS" | head -n1 || true)"
    [ -n "$line" ] || die "no checksum for $name in SHA256SUMS"
    (cd "$TMP" && printf '%s\n' "$line" | sha256sum -c --quiet -) || die "checksum mismatch: $name"
}

fetch SHA256SUMS

# Firecracker's own release: firecracker-<tag>-<arch>.tgz with a .sha256.txt beside it,
# extracting to release-<tag>-<arch>/firecracker-<tag>-<arch>.
install_firecracker() {
    local base="https://github.com/firecracker-microvm/firecracker/releases" tag="$FIRECRACKER" tgz dir
    if [ "$tag" = latest ]; then
        tag="$(curl -fsSIL -o /dev/null -w '%{url_effective}' "$base/latest" | sed 's|.*/||')"
        [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "could not work out the latest Firecracker release (got '$tag'); pass --firecracker vX.Y.Z"
    fi
    tgz="firecracker-$tag-$ARCH.tgz"
    mkdir -p "$TMP/fc"
    curl -fsSL --retry 3 -o "$TMP/fc/$tgz" "$base/download/$tag/$tgz" || die "download failed: $base/download/$tag/$tgz"
    curl -fsSL --retry 3 -o "$TMP/fc/$tgz.sha256.txt" "$base/download/$tag/$tgz.sha256.txt" || die "download failed: $tgz.sha256.txt"
    (cd "$TMP/fc" && sha256sum -c --quiet "$tgz.sha256.txt") || die "checksum mismatch: $tgz"
    tar -xzf "$TMP/fc/$tgz" -C "$TMP/fc"
    dir="$TMP/fc/release-$tag-$ARCH"
    [ -f "$dir/firecracker-$tag-$ARCH" ] || die "$tgz does not contain firecracker-$tag-$ARCH"
    mkdir -p "$PREFIX/bin" 2>/dev/null || die "cannot create $PREFIX/bin: run with sudo (--binaries-only) or choose --prefix"
    install -m 0755 "$dir/firecracker-$tag-$ARCH" "$PREFIX/bin/firecracker"
    say "installed $PREFIX/bin/firecracker ($tag)"
}

install_binaries() {
    mkdir -p "$TMP/bin"
    [ -z "$FIRECRACKER" ] || install_firecracker
    local assets=("$LAUNCHER_ASSET")
    [ -z "$DRIVER_ASSET" ] || assets+=("$DRIVER_ASSET")
    [ -z "$KERNEL_ASSET" ] || assets+=("$KERNEL_ASSET")
    local asset
    for asset in "${assets[@]}"; do
        fetch "$asset"
        verify "$asset"
        tar -xzf "$TMP/$asset" -C "$TMP/bin"
    done
    mkdir -p "$LIBEXEC" 2>/dev/null || die "cannot create $LIBEXEC: run with sudo (--binaries-only) or choose --prefix"
    install -m 0755 "$TMP/bin/openshell-firecracker-launcher" "$LIBEXEC/openshell-firecracker-launcher"
    say "installed $LIBEXEC/openshell-firecracker-launcher"
    if [ -n "$DRIVER_ASSET" ]; then
        install -m 0755 "$TMP/bin/openshell-driver-firecracker" "$LIBEXEC/openshell-driver-firecracker"
        say "installed $LIBEXEC/openshell-driver-firecracker"
        # Releases before the driver was renamed installed it as openshell-driver-vm. A
        # unit from then still runs that file, so it is left in place.
        if [ -e "$LIBEXEC/openshell-driver-vm" ]; then
            say "note: $LIBEXEC/openshell-driver-vm is from an older release. The service unit now"
            say "      runs openshell-driver-firecracker; remove the old file once yours does too."
        fi
        install_openshell_runtime
        warn_if_gateway_differs
    fi
    if [ -n "$KERNEL_ASSET" ]; then
        install -m 0644 "$TMP/bin/vmlinux" "$LIBEXEC/vmlinux"
        say "installed $LIBEXEC/vmlinux"
    fi
    install_apparmor_profile
    [ "$SUBUIDS" -eq 0 ] || setup_subuids
}

# True if /etc/$1 (subuid or subgid) already gives user $2 a range.
has_id_range() { grep -q "^$2:" "/etc/$1" 2>/dev/null; }

# Per-VM uids: each VMM runs as a subordinate uid of its own. Needs root. Every
# step is skipped when already done, and a step that cannot be done says so rather
# than failing the install: the plugin falls back to running VMMs as the driver's user.
setup_subuids() {
    local user="${RUN_USER:-${SUDO_USER:-}}"
    if [ "$(id -u)" -ne 0 ]; then
        say "note: per-VM uids need root; re-run with sudo --binaries-only, or pass --no-subuids."
        return 0
    fi
    if [ -z "$user" ] || [ "$user" = root ] || ! id "$user" >/dev/null 2>&1; then
        say "note: per-VM uids need the user who will run the driver: pass --user NAME (skipped)."
        return 0
    fi

    # Ranges of 65536 ids, after every range already allocated.
    local start file
    start="$(cat /etc/subuid /etc/subgid 2>/dev/null | awk -F: 'BEGIN { m = 100000 } { e = $2 + $3; if (e > m) m = e } END { print m }')"
    for file in subuid subgid; do
        if has_id_range "$file" "$user"; then
            say "unchanged /etc/$file (already has a range for $user)"
        else
            printf '%s:%s:65536\n' "$user" "$start" >> "/etc/$file"
            say "added a range for $user to /etc/$file ($start, 65536 ids)"
            start=$((start + 65536))
        fi
    done

    if command -v newuidmap >/dev/null 2>&1 && command -v newgidmap >/dev/null 2>&1; then
        say "unchanged uidmap (newuidmap and newgidmap are installed)"
    elif command -v apt-get >/dev/null 2>&1; then
        apt-get install -y uidmap && say "installed the uidmap package" \
            || say "warning: could not install uidmap; install the package that provides newuidmap and newgidmap" >&2
    else
        say "note: install the package that provides newuidmap and newgidmap (uidmap, or shadow-utils)."
    fi

    if [ -e /dev/kvm ]; then
        printf '%s\n' '# Installed by the OpenShell Firecracker plugin: per-VM uids need /dev/kvm usable by' \
            '# every user. Remove this file to restrict it to the kvm group again.' \
            'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' > "$TMP/kvm-rule"
        place "$TMP/kvm-rule" /etc/udev/rules.d/99-openshell-firecracker-kvm.rules 0644
        say "note: /dev/kvm is now usable by every local user (so VMMs can run as their own uid)."
        if command -v udevadm >/dev/null 2>&1; then
            udevadm control --reload-rules && udevadm trigger --name-match=kvm \
                || say "warning: could not apply the udev rule now; it applies at the next boot" >&2
        fi
    else
        say "note: /dev/kvm does not exist on this host, so there is no KVM rule to install."
    fi
}

# Let the launcher, and only the launcher, create user namespaces on hosts where
# AppArmor restricts them. Needs root, like the rest of --binaries-only.
install_apparmor_profile() {
    apparmor_restricts_userns || return 0
    local profile=/etc/apparmor.d/openshell-firecracker-launcher
    if [ "$(id -u)" -ne 0 ] || [ ! -d /etc/apparmor.d ] || ! command -v apparmor_parser >/dev/null 2>&1; then
        say "note: this host restricts unprivileged user namespaces with AppArmor, and the"
        say "      launcher needs them. Re-run with sudo --binaries-only to install a profile"
        say "      that allows it, or see the README, \"User namespaces\"."
        return 0
    fi
    cat > "$TMP/apparmor-profile" <<EOF
abi <abi/4.0>,
include <tunables/global>

profile openshell-firecracker-launcher $LIBEXEC/openshell-firecracker-launcher flags=(unconfined) {
  userns,

  include if exists <local/openshell-firecracker-launcher>
}
EOF
    place "$TMP/apparmor-profile" "$profile" 0644
    if apparmor_parser -r "$profile"; then
        say "loaded the AppArmor profile (allows user namespaces for the launcher only)"
    else
        say "warning: could not load $profile; see the README, \"User namespaces\"" >&2
    fi
}

# The driver is built on OpenShell's VM driver, and talks to the gateway through the
# supervisor and guest binaries it is pointed at. Those come from the installed OpenShell
# (see find_openshell_runtime), so they match the gateway; the driver's own code is built
# from one OpenShell commit, and the protocol is not stable across revisions. A gateway's
# version cannot be mapped to a revision, so this reports both and leaves the comparison to
# the operator.
warn_if_gateway_differs() {
    fetch openshell-commit.txt
    verify openshell-commit.txt
    local built gateway
    built="$(tr -d '[:space:]' < "$TMP/openshell-commit.txt")"
    say "the driver was built from OpenShell commit $built"
    command -v openshell-gateway >/dev/null 2>&1 || return 0
    gateway="$(openshell-gateway --version 2>/dev/null | head -n1 || true)"
    [ -z "$gateway" ] || say "your gateway reports: $gateway"
    say "note: the gateway must come from a compatible OpenShell revision; the protocol"
    say "      is not stable across revisions. See the README, \"Compatibility\"."
}

# The OpenShell release the installed gateway comes from, as a tag such as v0.1.14: the
# --openshell-version given, else the version `openshell-gateway --version` reports. A
# development build's version names no release, so it needs the option.
openshell_release_tag() {
    if [ -n "$OPENSHELL_TAG" ]; then
        printf '%s\n' "$OPENSHELL_TAG"
        return 0
    fi
    command -v openshell-gateway >/dev/null 2>&1 || return 1
    local version
    version="$(openshell-gateway --version 2>/dev/null | head -n1 \
        | grep -oE '[0-9]+\.[0-9]+\.[0-9]+(-pre\.[0-9]+)?' | head -n1 || true)"
    [ -n "$version" ] || return 1
    printf 'v%s\n' "$version"
}

# Download one OpenShell release asset ($2, checked against the checksum file $3 of the
# release tagged $1) into $TMP, and install the one file in its tarball as $4 in $LIBEXEC.
fetch_openshell_binary() {
    local tag="$1" asset="$2" sums="$3" name="$4" base line
    if [ -n "$FROM" ]; then
        base="file://$FROM"
    else
        base="https://github.com/$OPENSHELL_REPO/releases/download/$tag"
    fi
    # A release that is not there (a pre-release tag has no GitHub release) is not fatal: the
    # driver and kernel are installed, and the caller says what to do.
    curl -fsSL --retry 3 -o "$TMP/$asset" "$base/$asset" \
        && curl -fsSL --retry 3 -o "$TMP/$sums" "$base/$sums" \
        || { say "warning: could not download $base/$asset" >&2; return 1; }
    line="$(grep -F -- "  $asset" "$TMP/$sums" | head -n1 || true)"
    [ -n "$line" ] || die "no checksum for $asset in $sums"
    (cd "$TMP" && printf '%s\n' "$line" | sha256sum -c --quiet -) || die "checksum mismatch: $asset"
    mkdir -p "$TMP/openshell-runtime"
    tar -xzf "$TMP/$asset" -C "$TMP/openshell-runtime"
    [ -f "$TMP/openshell-runtime/$name" ] || die "$asset holds no $name"
    install -m 0755 "$TMP/openshell-runtime/$name" "$LIBEXEC/$name"
    say "installed $LIBEXEC/$name (OpenShell $tag)"
}

# The guest sandbox and the host supervisor are not part of this release and are not
# installed with OpenShell's packages: OpenShell publishes them with each release. So
# download the ones from the release the installed gateway comes from, so they match it;
# unless both were given. Needs the gateway on PATH (as root, sudo may drop it: pass
# --openshell-version then).
install_openshell_runtime() {
    [ -z "$SANDBOX_RUNTIME" ] || [ -z "$SUPERVISOR_BIN" ] || return 0
    local tag
    if ! tag="$(openshell_release_tag)"; then
        say "warning: cannot tell which OpenShell release your gateway is (no openshell-gateway on" >&2
        say "         PATH, or a development build). Pass --openshell-version vX.Y.Z, or install" >&2
        say "         the guest sandbox and supervisor yourself and pass their paths." >&2
        return 0
    fi
    [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-pre\.[0-9]+)?$ ]] || die "invalid --openshell-version: $tag"
    say "installing the OpenShell guest sandbox and supervisor from release $tag"
    local failed=0
    if [ -z "$SANDBOX_RUNTIME" ]; then
        fetch_openshell_binary "$tag" "openshell-sandbox-$ARCH-unknown-linux-musl.tar.gz" \
            openshell-sandbox-checksums-sha256.txt openshell-sandbox || failed=1
    fi
    if [ -z "$SUPERVISOR_BIN" ] && [ "$failed" -eq 0 ]; then
        fetch_openshell_binary "$tag" "openshell-supervisor-$ARCH-unknown-linux-gnu.tar.gz" \
            openshell-supervisor-checksums-sha256.txt openshell-supervisor || failed=1
    fi
    if [ "$failed" -ne 0 ]; then
        say "warning: OpenShell $tag publishes no sandbox and supervisor assets. A pre-release tag" >&2
        say "         has no GitHub release. The final release of the same version has them:" >&2
        say "         rerun with --openshell-version ${tag%%-pre.*} to use it, but its supervisor" >&2
        say "         may not speak your pre-release gateway's protocol exactly. Or pass the paths." >&2
    fi
}

# The first existing file called one of the names ($2...) in the directories that hold
# the installed OpenShell: beside the gateway, then the usual libexec and bin directories.
# $1 names the thing for the caller; prints the path, or nothing.
find_openshell_file() {
    shift
    local dirs=() gateway dir name
    if gateway="$(command -v openshell-gateway 2>/dev/null)"; then
        dirs+=("$(dirname "$(readlink -f "$gateway")")")
    fi
    dirs+=("$LIBEXEC" /usr/libexec/openshell /usr/lib/openshell /usr/local/libexec/openshell
           /usr/local/bin /usr/bin)
    for dir in "${dirs[@]}"; do
        for name in "$@"; do
            if [ -f "$dir/$name" ] && [ -x "$dir/$name" ]; then
                printf '%s\n' "$dir/$name"
                return 0
            fi
        done
    done
}

# Set SANDBOX_RUNTIME and SUPERVISOR_BIN, unless given: the installed OpenShell's own, so
# they match the gateway. Neither is bundled with this release. A file that is not found is
# left empty, with a warning; the driver refuses to start until it is set.
find_openshell_runtime() {
    [ -n "$SANDBOX_RUNTIME" ] || SANDBOX_RUNTIME="$(find_openshell_file sandbox openshell-sandbox)"
    [ -n "$SUPERVISOR_BIN" ] || SUPERVISOR_BIN="$(find_openshell_file supervisor openshell-supervisor openshell-sandbox)"
    local what flag value
    for what in SANDBOX_RUNTIME SUPERVISOR_BIN; do
        value="${!what}"
        case "$what" in
            SANDBOX_RUNTIME) flag=--sandbox-runtime-path ;;
            *) flag=--supervisor-bin ;;
        esac
        case "$value" in
            *[$'\n|&\\']*) die "$flag: use a path without newlines or the characters | & \\: $value" ;;
        esac
        if [ -z "$value" ]; then
            say "warning: found no installed OpenShell file for $flag (looked beside" >&2
            say "         openshell-gateway and in /usr/libexec/openshell). Pass $flag, or set" >&2
            say "         it in the env file; the driver will not start without it." >&2
        elif [ ! -f "$value" ]; then
            die "$flag: not a file: $value"
        else
            say "using $value for $flag"
        fi
    done
}

# Set NAME=VALUE in the env file at $1 (a template or a kept file) when the line is empty
# or absent; a value you set is left alone.
set_runtime_variable() {
    local file="$1" name="$2" value="$3"
    [ -n "$value" ] || return 0
    if grep -q "^$name=." "$file"; then
        return 0
    elif grep -q "^$name=\$" "$file"; then
        sed -i "s|^$name=\$|$name=$value|" "$file"
    else
        printf '\n# Added by install.sh: from the installed OpenShell.\n%s=%s\n' "$name" "$value" >> "$file"
    fi
}

# Install $1 as $2 with mode $3, never overwriting a file that differs: write
# $2.new beside it instead. Nothing is written when $2 already matches, or when
# $2.new already holds this version (a repeat run), so reruns leave files alone.
place() {
    local src="$1" dest="$2" mode="$3"
    local own=()
    if [ -n "$OWNER" ] && [ "${dest#"$CONFIG_HOME"/}" != "$dest" ]; then
        # Create missing parents owned by the user, not root.
        local d="$CONFIG_HOME" part
        for part in $(dirname "${dest#"$CONFIG_HOME"/}" | tr / ' '); do
            [ "$part" = . ] && continue
            d="$d/$part"
            [ -d "$d" ] || install -d -m 0755 -o "$OWNER" "$d"
        done
        own=(-o "$OWNER")
    fi
    mkdir -p "$(dirname "$dest")"
    if [ ! -e "$dest" ]; then
        install -m "$mode" ${own[@]+"${own[@]}"} "$src" "$dest"
        say "installed $dest"
    elif cmp -s "$src" "$dest"; then
        say "unchanged $dest"
    elif [ -e "$dest.new" ] && cmp -s "$src" "$dest.new"; then
        say "unchanged $dest.new (your $dest differs from this version)"
    else
        install -m "$mode" ${own[@]+"${own[@]}"} "$src" "$dest.new"
        say "kept your $dest; the new version is $dest.new"
    fi
}

install_config() {
    fetch examples.tar.gz
    verify examples.tar.gz
    tar -xzf "$TMP/examples.tar.gz" -C "$TMP"
    local ex="$TMP/examples"

    # Point the unit and env file at where the binaries were installed.
    sed "s|/usr/local/libexec/openshell-firecracker|$LIBEXEC|g" \
        "$ex/openshell-driver-firecracker.service" > "$TMP/unit"
    sed -e "s|/usr/local/libexec/openshell-firecracker|$LIBEXEC|g" \
        -e "s|/home/USER|$RUN_HOME|g" \
        "$ex/firecracker-driver.env" > "$TMP/env"

    # The sandbox runtime and the supervisor come from the installed OpenShell, so they match
    # the gateway; a file you already have keeps the values you set.
    find_openshell_runtime
    set_runtime_variable "$TMP/env" OPENSHELL_VM_SANDBOX_RUNTIME_PATH "$SANDBOX_RUNTIME"
    set_runtime_variable "$TMP/env" OPENSHELL_VM_SUPERVISOR_BIN "$SUPERVISOR_BIN"

    place "$TMP/unit" "$CONFIG_HOME/systemd/user/openshell-driver-firecracker.service" 0644
    place "$ex/gateway-dropin.conf" \
        "$CONFIG_HOME/systemd/user/openshell-gateway.service.d/firecracker.conf" 0644
    place "$TMP/env" "$CONFIG_HOME/openshell/firecracker-driver.env" 0600

    # An env file from an earlier install is kept as it is, but without this variable
    # the driver boots libkrun VMs, so add it when it is missing.
    local envfile="$CONFIG_HOME/openshell/firecracker-driver.env"
    # A kept env file from before the runtime was the operator's to supply lacks these two.
    if [ -f "$envfile" ] && [ "$DRY_RUN" -eq 0 ]; then
        local name
        for name in OPENSHELL_VM_SANDBOX_RUNTIME_PATH OPENSHELL_VM_SUPERVISOR_BIN; do
            grep -q "^$name=" "$envfile" && continue
            case "$name" in
                OPENSHELL_VM_SANDBOX_RUNTIME_PATH) set_runtime_variable "$envfile" "$name" "$SANDBOX_RUNTIME" ;;
                *) set_runtime_variable "$envfile" "$name" "$SUPERVISOR_BIN" ;;
            esac
            grep -q "^$name=" "$envfile" && say "added $name to $envfile"
        done
    fi
    if [ -f "$envfile" ] && ! grep -q '^[[:space:]]*OPENSHELL_VM_LAUNCHER_BIN=' "$envfile"; then
        printf '\n# Added by install.sh: run the plugin for every VM.\nOPENSHELL_VM_LAUNCHER_BIN=%s\n' \
            "$LIBEXEC/openshell-firecracker-launcher" >> "$envfile"
        say "added OPENSHELL_VM_LAUNCHER_BIN to $envfile"
    fi
    # Show newer optional settings in a kept env file too, commented out so the
    # behavior does not change.
    if [ -f "$envfile" ] && ! grep -q 'OPENSHELL_VM_FIRECRACKER_LOG_LEVEL' "$envfile"; then
        printf '\n%s\n%s\n%s\n' \
            "# Added by install.sh. Firecracker's own log level, written to each sandbox's" \
            "# rootfs-console.log: off, error, warn (default), info, debug or trace." \
            "# OPENSHELL_VM_FIRECRACKER_LOG_LEVEL=warn" >> "$envfile"
        say "added a commented-out OPENSHELL_VM_FIRECRACKER_LOG_LEVEL to $envfile"
    fi
    if [ -f "$envfile" ] && ! grep -q 'OPENSHELL_VM_FIRECRACKER_ZRAM_PERCENT' "$envfile"; then
        printf '\n%s\n%s\n%s\n%s\n' \
            "# Added by install.sh. Compressed swap (zram) in each guest, as a percentage of" \
            "# its memory: 0 to 200, 0 for none. Raise OPENSHELL_VM_DRIVER_MEM_MIB (default" \
            "# 2048) to give VMs more memory." \
            "# OPENSHELL_VM_FIRECRACKER_ZRAM_PERCENT=50" >> "$envfile"
        say "added a commented-out OPENSHELL_VM_FIRECRACKER_ZRAM_PERCENT to $envfile"
    fi
    if [ -f "$envfile" ] && ! grep -q 'OPENSHELL_VM_MAX_MEM_MIB' "$envfile"; then
        printf '\n%s\n%s\n%s\n' \
            "# Added by install.sh. Largest --memory a sandbox may ask for, in MiB." \
            "# Unset: no more than the default memory, OPENSHELL_VM_DRIVER_MEM_MIB (2048)." \
            "# OPENSHELL_VM_MAX_MEM_MIB=8192" >> "$envfile"
        say "added a commented-out OPENSHELL_VM_MAX_MEM_MIB to $envfile"
    fi
    if [ -f "$envfile" ] && ! grep -q 'OPENSHELL_VM_MAX_VCPUS' "$envfile"; then
        printf '\n%s\n%s\n%s\n' \
            "# Added by install.sh. Largest --cpu a sandbox may ask for, at most 32." \
            "# Unset: no more than the default vCPUs, OPENSHELL_VM_DRIVER_VCPUS (2)." \
            "# OPENSHELL_VM_MAX_VCPUS=8" >> "$envfile"
        say "added a commented-out OPENSHELL_VM_MAX_VCPUS to $envfile"
    fi
}

[ "$DO_BINARIES" -eq 0 ] || install_binaries
[ "$DO_CONFIG" -eq 0 ] || install_config

cat <<EOF

Installed. Still to do (the installer does not guess these):

  1. Install OpenShell (0.1.x) and Firecracker (1.16.1 or newer) if you have not:
       see the README, "Install".
       The launcher finds Firecracker beside itself, on PATH, or in /usr/local/bin,
       /usr/bin or /opt/firecracker, and the guest kernel at $LIBEXEC/vmlinux.
       Set OPENSHELL_VM_FIRECRACKER_BIN or OPENSHELL_VM_FIRECRACKER_KERNEL in the env
       file only to put either somewhere else.
       The driver needs OpenShell's guest sandbox and host supervisor as files, from the
       same release as your gateway. This installer used the ones installed beside the
       gateway; if the env file's OPENSHELL_VM_SANDBOX_RUNTIME_PATH or
       OPENSHELL_VM_SUPERVISOR_BIN is empty, your OpenShell install does not provide them:
       set them there (or rerun with --sandbox-runtime-path and --supervisor-bin).
  2. Edit $CONFIG_HOME/openshell/firecracker-driver.env:
       OPENSHELL_GRPC_ENDPOINT, OPENSHELL_VM_TLS_CA, OPENSHELL_VM_DRIVER_STATE_DIR and
       the image. Replace USER.
  3. Register the driver in $CONFIG_HOME/openshell/gateway.toml:

       [openshell]
       version = 2          # required: the gateway refuses a file without it

       [openshell.gateway]
       compute_driver = "firecracker"

       [openshell.drivers.firecracker]
       socket_path = "/run/user/$RUN_UID/openshell-firecracker/driver.sock"

  4. Check the host, with the env file's values:
       set -a; . $CONFIG_HOME/openshell/firecracker-driver.env; set +a
       $LIBEXEC/openshell-firecracker-launcher check
  5. Start it, then restart the gateway:
       systemctl --user daemon-reload
       systemctl --user enable --now openshell-driver-firecracker.service
       systemctl --user restart openshell-gateway.service
EOF
