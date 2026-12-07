#!/bin/sh
# What every Pumpkin controller installs on Ubuntu 24.04, whichever its target: BuildKit (with an
# OCI worker for AWS EC2 controllers, or a containerd worker + containerd/runc for local containerd
# controllers) at the versions pinned here; the rest from the snapshot of Ubuntu's archive pinned
# here, and from its live security pocket; and a Pumpkin release, checked by its SHA-256.
# deploy/aws's first boot and deploy/containerd's image run it as root.
#
#   install.sh sources                    configure the pinned Ubuntu archive snapshot and security
#                                         pocket
#   install.sh buildkit [<package>...]    install BuildKit, buildctl, CNI, and each <package>
#   install.sh containerd [<package>...]  install containerd, runc, BuildKit, buildctl, CNI, and
#                                         each <package>
#   install.sh release <line> <dir>       unpack into <dir> the release that <line>, a
#                                         `.pumpkinversion` line, pins
set -o errexit -o nounset

SNAPSHOT=20261101T000000Z
BUILDKIT=v0.35.1
BUILDKIT_SHA256=b248c2b91698aafef11818fe8b681dc5e341581f7d5676709ff45ca1f29b0408
CNI_PLUGINS=v1.10.0
CNI_PLUGINS_SHA256=ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853

# `apt-get` with the arguments given, tried again 5 s apart while it fails, 6 times in all: a first
# boot's apt-daily may hold a lock of apt's, and apt waits for none but dpkg's frontend lock, as it
# takes the others with a lock that doesn't wait. So cloud-init tries an apt command again, for up
# to 30 s, while another apt holds apt's locks:
# https://salsa.debian.org/apt-team/apt/-/blob/db797312548f6e7d6d1d1faa9f1e48c1e521d290/apt-pkg/contrib/fileutl.cc#L279
# https://github.com/canonical/cloud-init/blob/905d10891051496bd196798b2a8e0d77f161db74/cloudinit/distros/debian.py#L202-L243
apt_get() {
    tries=1
    until DEBIAN_FRONTEND=noninteractive apt-get "$@"; do
        [ "$tries" -lt 6 ] || return 1
        tries=$((tries + 1))
        sleep 5
    done
}

# Over HTTPS, for every suite, as the image's sources name the archive's and the security
# pocket's. The security pocket is the live one, as a snapshot holds no fix past its date.
# Ubuntu's guide to snapshots says to check that pocket so as not to install a vulnerable
# package. Canonical serves it over HTTPS:
# https://github.com/canonical/ubuntu-server-documentation/blob/978ccbd1fe74f4d88216382ebf9c2eb695c684a0/docs/how-to/software/snapshot-service.md?plain=1#L243-L250
# https://bugs.launchpad.net/ubuntu/+bug/1464064/comments/46
ubuntu_sources() {
    cat > /etc/apt/sources.list.d/ubuntu.sources <<SOURCES
Types: deb
URIs: https://snapshot.ubuntu.com/ubuntu/$SNAPSHOT/
Suites: noble noble-updates noble-backports
Components: main restricted universe multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg

Types: deb
URIs: https://security.ubuntu.com/ubuntu/
Suites: noble-security
Components: main restricted universe multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
SOURCES
}

install_buildkit() {
    tmp=$(mktemp --directory)
    trap 'rm --recursive --force "$tmp"' EXIT
    curl --fail --silent --show-error --location --proto '=https' \
        --output "$tmp/buildkit.tar.gz" \
        "https://github.com/moby/buildkit/releases/download/$BUILDKIT/buildkit-$BUILDKIT.linux-amd64.tar.gz"
    echo "$BUILDKIT_SHA256  $tmp/buildkit.tar.gz" | sha256sum --check --strict
    mkdir --parents "$tmp/extract"
    tar --extract --gzip --file="$tmp/buildkit.tar.gz" --directory="$tmp/extract"
    install --mode=0755 "$tmp/extract/bin/"* /usr/local/bin/
    curl --fail --silent --show-error --location --proto '=https' \
        --output "$tmp/cni.tgz" \
        "https://github.com/containernetworking/plugins/releases/download/$CNI_PLUGINS/cni-plugins-linux-amd64-$CNI_PLUGINS.tgz"
    echo "$CNI_PLUGINS_SHA256  $tmp/cni.tgz" | sha256sum --check --strict
    mkdir --parents /opt/cni/bin /etc/buildkit
    tar --extract --gzip --file="$tmp/cni.tgz" --directory=/opt/cni/bin
    # Bridge + masquerade isolates build containers in their own network namespace (1 extra routed
    # hop), so EC2's IMDSv2 hop limit of 1 blocks 169.254.169.254 from build containers.
    cat > /etc/buildkit/cni.json <<'CNI'
{
  "cniVersion": "1.0.0",
  "name": "buildkit",
  "type": "bridge",
  "bridge": "buildkit0",
  "isDefaultGateway": true,
  "forceAddress": false,
  "ipMasq": true,
  "hairpinMode": true,
  "ipam": {
    "type": "host-local",
    "ranges": [
      [{
        "subnet": "10.10.0.0/16"
      }]
    ]
  }
}
CNI
    cat > /etc/sysctl.d/90-pumpkin-buildkit.conf <<'SYSCTL'
net.ipv4.ip_forward = 1
SYSCTL
    if [ -w /proc/sys/net/ipv4/ip_forward ]; then
        sysctl --system
    fi
    cat > /etc/systemd/system/buildkit.socket <<'SOCKET'
[Unit]
Description=BuildKit
Documentation=https://github.com/moby/buildkit

[Socket]
ListenStream=%t/buildkit/buildkitd.sock
SocketUser=root
SocketGroup=pumpkin
SocketMode=0660

[Install]
WantedBy=sockets.target
SOCKET
    cat > /etc/systemd/system/buildkit.service <<'SERVICE'
[Unit]
Description=BuildKit
Requires=buildkit.socket
After=buildkit.socket
Documentation=https://github.com/moby/buildkit

[Service]
Type=notify
ExecStart=/usr/local/bin/buildkitd --addr fd:// --config /etc/buildkit/buildkitd.toml
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
SERVICE
}

case "${1-}" in
sources)
    ubuntu_sources
    ;;
buildkit)
    shift
    ubuntu_sources
    apt_get update
    apt_get install --yes --no-install-recommends ca-certificates curl iptables "$@"
    install_buildkit
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload
    fi
    ;;
containerd)
    shift
    ubuntu_sources
    apt_get update
    apt_get install --yes --no-install-recommends ca-certificates curl iptables containerd runc "$@"
    install_buildkit
    mkdir --parents /etc/containerd /etc/systemd/system/buildkit.service.d
    if pumpkin_group=$(getent group pumpkin); then
        pumpkin_gid=$(printf '%s\n' "$pumpkin_group" | cut --delimiter=: --fields=3)
    elif existing_group=$(getent group 1001); then
        echo "install.sh: GID 1001 is already used by group '${existing_group%%:*}': create the 'pumpkin' group first" >&2
        exit 1
    else
        groupadd --gid 1001 pumpkin
        pumpkin_gid=1001
    fi
    cat > /etc/containerd/config.toml <<CONTAINERD
version = 2

[grpc]
gid = $pumpkin_gid
CONTAINERD
    cat > /etc/buildkit/buildkitd.toml <<'BUILDKITD'
[worker.oci]
enabled = false

[worker.containerd]
enabled = true
namespace = "pumpkin"
networkMode = "cni"
cniConfigPath = "/etc/buildkit/cni.json"
cniBinaryPath = "/opt/cni/bin"
BUILDKITD
    cat > /etc/systemd/system/buildkit.service.d/containerd.conf <<'DROPIN'
[Unit]
Requires=containerd.service
After=containerd.service
DROPIN
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload
    fi
    systemctl enable containerd.service buildkit.socket
    ;;
release)
    dir=$(realpath --canonicalize-missing "$3")
    IFS=' ' read -r tag commit sha256 extra <<EOF
$2
EOF
    if [ -z "${tag:-}" ] || [ -z "${commit:-}" ] || [ -z "${sha256:-}" ] || [ -n "${extra:-}" ] \
        || [ "$2" != "$tag $commit $sha256" ]; then
        echo "pumpkin: release pin must be '<tag> <commit> <sha256>'" >&2
        exit 1
    fi
    if ! printf '%s\n' "$tag" | LC_ALL=C grep --quiet --extended-regexp '^[A-Za-z0-9][A-Za-z0-9._-]*$'; then
        echo "pumpkin: invalid release tag '$tag'" >&2
        exit 1
    fi
    parent=$(dirname "$dir")
    mkdir --parents "$parent"
    stage=$(mktemp --directory "$parent/.stage.XXXXXX")
    trap 'rm --recursive --force "$stage"' EXIT
    curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
        --output "$stage/pumpkin.tar.xz" \
        "https://github.com/FrontierCS/Pumpkin/releases/download/$tag/pumpkin-$tag-x86_64-unknown-linux-musl.tar.xz"
    printf '%s  %s\n' "$sha256" "$stage/pumpkin.tar.xz" | sha256sum --check --strict
    mkdir --mode=0755 "$stage/release"
    tar --extract --xz --no-same-owner --file="$stage/pumpkin.tar.xz" --directory="$stage/release"
    found=$(tr --delete '\r\n' < "$stage/release/commit")
    if [ "$found" != "$commit" ]; then
        echo "pumpkin: release $tag names commit $found, not $commit" >&2
        exit 1
    fi
    printf '%s %s %s\n' "$tag" "$commit" "$sha256" > "$stage/release/.pin"
    chmod 0644 "$stage/release/.pin"
    chmod 0755 "$stage/release"
    mv --no-target-directory "$stage/release" "$dir"
    ;;
*)
    echo "usage: $0 sources | buildkit [<package>...] | containerd [<package>...] | release <line> <dir>" >&2
    exit 2
    ;;
esac
