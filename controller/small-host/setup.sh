#!/bin/bash
# Prepares a small shared Linux host for RunnerPool: one light container worker and Colab workers.
#   setup.sh check  host.conf             report conflicts; changes nothing
#   setup.sh install host.conf RUNNERPOOLD  install; RUNNERPOOLD is the built controller binary
#   setup.sh verify                       run the light image once and test its isolation
# install runs check first and stops if it fails. It writes no credentials and neither enables nor
# starts the controller. Running it again is safe while no container worker is running.
set -euo pipefail
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
here=$(cd "$(dirname "$0")" && pwd)
U=rp-worker; ID=2002; IMAGE=localhost/rp-light:2.339.0
HOME_IMG=/var/lib/runnerpool/$U-home.img
SECCOMP=/etc/gh-runner/omnilink-seccomp.json   # the path controller/runnerpool uses
PACKAGES=(podman crun slirp4netns uidmap catatonit nftables jq bc curl ca-certificates)
die() { echo "setup: $*" >&2; exit 1; }
# The bus address is set because a root login exports its own: with that one, Podman cannot reach the
# worker's systemd, and runs containers without their limits after only a warning.
as_worker() {
  (cd / && runuser -u $U -- env XDG_RUNTIME_DIR=/run/user/$ID DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$ID/bus HOME=/home/$U "$@")
}

load_conf() {
  [ -f "$1" ] || die "no settings file: $1"
  # shellcheck disable=SC1090
  . "$1"
  : "${SUBID_START:?}" "${HOME_GIB:?}" "${WORKERS_CPU:?}" "${WORKERS_MEMORY:?}"
  DENY_CIDRS=${DENY_CIDRS:-}; HIDE_PATHS=${HIDE_PATHS:-}
  [[ $SUBID_START =~ ^[0-9]+$ && $HOME_GIB =~ ^[1-9][0-9]*$ ]] || die "SUBID_START and HOME_GIB must be numbers"
  [[ $WORKERS_CPU =~ ^[1-9][0-9]*%$ && $WORKERS_MEMORY =~ ^[1-9][0-9]*[MG]$ ]] || die "WORKERS_CPU is like 100%, WORKERS_MEMORY like 1280M"
  [[ -z $DENY_CIDRS || $DENY_CIDRS =~ ^[0-9./]+(,[0-9./]+)*$ ]] || die "DENY_CIDRS: comma-separated IPv4 CIDRs, no spaces"
  [[ -z $HIDE_PATHS || $HIDE_PATHS =~ ^/[A-Za-z0-9_./-]*(\ /[A-Za-z0-9_./-]*)*$ ]] || die "HIDE_PATHS: space-separated absolute paths"
}

egress_rules() { sed "s|@DENY@|${DENY_CIDRS:+${DENY_CIDRS//,/, }, }|" "$here/egress.nft.in"; }

check() {
  local bad=0 f name start count have
  ok() { echo "ok    $*"; }
  no() { echo "FAIL  $*"; bad=1; }
  [ "$(id -u)" = 0 ] || die "run as root"
  [ "$(uname -m)" = x86_64 ] && ok "x86_64" || no "the worker image is x86_64 only"
  [ -d /run/systemd/system ] && ok "systemd" || no "systemd is not running"
  [ "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs ] && ok "cgroup v2" || no "cgroup v2 is needed for the limits"
  command -v apt-get >/dev/null && ok "apt" || no "packages are installed with apt"

  name=$(getent passwd $ID | cut -d: -f1 || true)
  [ -z "$name" ] || [ "$name" = $U ] && ok "uid $ID is free or $U's" || no "uid $ID belongs to $name"
  name=$(getent group $ID | cut -d: -f1 || true)
  [ -z "$name" ] || [ "$name" = $U ] && ok "gid $ID is free or $U's" || no "gid $ID belongs to $name"
  have=$(getent passwd $U | cut -d: -f3 || true)
  [ -z "$have" ] || [ "$have" = $ID ] && ok "$U is free or uid $ID" || no "$U exists with uid $have"

  for f in /etc/subuid /etc/subgid; do
    [ -f $f ] || continue
    have=
    while IFS=: read -r name start count; do
      [[ $start =~ ^[0-9]+$ && $count =~ ^[0-9]+$ ]] || continue
      [ "$name" != $U ] || continue
      if [ $((start < SUBID_START + 65536 && SUBID_START < start + count)) = 1 ]; then have="$have $name"; fi
    done < $f
    [ -z "$have" ] && ok "$f: $SUBID_START-$((SUBID_START + 65535)) is free" || no "$f: $SUBID_START-$((SUBID_START + 65535)) overlaps$have"
  done

  have=$(($(df --output=avail -B1M /var | tail -1) / 1024))
  [ "$have" -gt $((HOME_GIB + 2)) ] && ok "disk: $have GiB free under /var" || no "disk: $have GiB free under /var, $HOME_GIB needed"
  [ ! -e /dev/net/tun ] && no "/dev/net/tun is missing (slirp4netns needs it)" || ok "/dev/net/tun"
  # Reloading a file that flushes everything would silently remove the workers' outbound rules.
  if [ "$(systemctl is-enabled nftables.service 2>/dev/null || true)" = enabled ] && grep -qsE '^[[:space:]]*flush[[:space:]]+ruleset' /etc/nftables.conf; then
    no "nftables.service is enabled and /etc/nftables.conf flushes every table"
  else ok "no firewall service flushes every table"; fi
  if command -v nft >/dev/null; then
    egress_rules | nft -c -f - 2>/dev/null && ok "outbound rules load" || no "outbound rules do not load: check DENY_CIDRS"
  fi
  [ -z "$(systemctl list-units --plain --no-legend 'rp-w-*')" ] && ok "no container worker is running" || no "container workers are running"
  # A conflicting podman service is not ours to switch off.
  ! command -v podman >/dev/null || [ -d /home/$U ] && ok "podman is new here, or ours" || echo "note  podman is already used here: its services are left as they are"
  return $bad
}

install_host() {
  local bin=$1 had_podman=1 unit
  [ -x "$bin" ] || die "not an executable: $bin"
  "$bin" --version >/dev/null || die "$bin does not run on this host"
  check || die "conflicts found; nothing was changed"
  ! systemctl is-active --quiet runnerpoold.service || die "runnerpoold is running; stop it first"

  export DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1
  command -v podman >/dev/null || had_podman=0
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends "${PACKAGES[@]}"
  if [ $had_podman = 0 ]; then   # no Podman socket or background updates
    for unit in podman.socket podman.service podman-auto-update.timer podman-auto-update.service \
                podman-restart.service podman-clean-transient.service; do
      systemctl disable --now $unit 2>/dev/null || true
    done
  fi

  getent group $U >/dev/null || groupadd -g $ID $U
  getent passwd $U >/dev/null || useradd -u $ID -g $ID -M -d /home/$U -s /usr/sbin/nologin $U
  for unit in /etc/subuid /etc/subgid; do   # useradd may have picked a range of its own
    sed -i "/^$U:/d" $unit; echo "$U:$SUBID_START:65536" >> $unit
  done

  install -d -m 755 /var/lib/runnerpool
  [ -f $HOME_IMG ] || { truncate -s "${HOME_GIB}G" $HOME_IMG; chmod 600 $HOME_IMG; mkfs.ext4 -q -L rp-worker-home $HOME_IMG; }
  grep -qF "$HOME_IMG " /etc/fstab || {
    cp -p /etc/fstab /etc/fstab.bak-pre-runnerpool
    echo "$HOME_IMG /home/$U ext4 loop,nodev,nosuid,nofail 0 0" >> /etc/fstab
  }
  systemctl daemon-reload
  install -d -m 700 /home/$U
  mountpoint -q /home/$U || mount /home/$U
  chown $U:$U /home/$U; chmod 700 /home/$U
  install -d -o $U -g $U -m 700 /home/$U/.config /home/$U/.config/containers /home/$U/build
  printf '[network]\ndefault_rootless_network_cmd = "slirp4netns"\n[engine]\nevents_logger = "file"\n' > /home/$U/.config/containers/containers.conf
  chown $U:$U /home/$U/.config/containers/containers.conf

  systemctl set-property user@$ID.service CPUQuota="$WORKERS_CPU" MemoryMax="$WORKERS_MEMORY" MemorySwapMax=0 TasksMax=1024
  loginctl enable-linger $U
  systemctl start user@$ID.service

  install -d -m 755 "$(dirname $SECCOMP)"
  jq -f "$here/seccomp.jq" /usr/share/containers/seccomp.json > $SECCOMP.new
  chmod 644 $SECCOMP.new; mv $SECCOMP.new $SECCOMP

  install -d -m 700 /etc/runnerpool
  egress_rules > /etc/runnerpool/egress.nft.new
  chmod 644 /etc/runnerpool/egress.nft.new; mv /etc/runnerpool/egress.nft.new /etc/runnerpool/egress.nft
  install -m 644 "$here/runnerpool-egress.service" "$here/runnerpool.slice" "$here/runnerpoold.service" /etc/systemd/system/
  install -D -m 644 "$here/rp-c.conf" /etc/systemd/system/rp-c-.service.d/10-small-host.conf
  install -D -m 644 "$here/rp-await.conf" /etc/systemd/system/rp-await-.service.d/10-small-host.conf
  for unit in runnerpoold rp-c- rp-await-; do
    if [ -n "$HIDE_PATHS" ]; then
      install -d -m 755 /etc/systemd/system/$unit.service.d
      printf '[Service]\nInaccessiblePaths=-%s\n' "${HIDE_PATHS// / -}" > /etc/systemd/system/$unit.service.d/20-host.conf
    else rm -f /etc/systemd/system/$unit.service.d/20-host.conf; fi
  done
  install -m 755 "$here/../runnerpool" /usr/local/sbin/runnerpool
  install -m 755 "$here/../colab/runnerpool-colab-worker" /usr/local/sbin/runnerpool-colab-worker
  install -m 755 "$here/../runnerpool-token-recv" /usr/local/sbin/runnerpool-token-recv
  install -m 755 "$here/runnerpool-launch" /usr/local/sbin/runnerpool-launch
  install -m 755 "$bin" /usr/local/sbin/runnerpoold.new; mv /usr/local/sbin/runnerpoold.new /usr/local/sbin/runnerpoold
  systemctl daemon-reload

  if ! as_worker podman image exists $IMAGE; then
    # Pulling needs the host's resolver, which the rules block. No worker exists yet, and the
    # rules are back before one can: the trap covers a failed build too.
    trap 'systemctl enable --now runnerpool-egress.service' EXIT
    systemctl stop runnerpool-egress.service 2>/dev/null || true
    nft delete table inet runnerpool 2>/dev/null || true
    install -o $U -g $U -m 644 "$here/Containerfile" /home/$U/build/Containerfile
    as_worker podman build --network slirp4netns -t $IMAGE /home/$U/build
    trap - EXIT
  fi
  systemctl enable runnerpool-egress.service
  systemctl restart runnerpool-egress.service
  echo "installed; the controller is neither enabled nor started"
}

verify() {
  local bad=0 out addr empty
  nft list table inet runnerpool >/dev/null || die "the outbound rules are not loaded"
  # A local listener on every address: a worker must not reach it by any of them.
  addr=$(ip -4 -o addr show scope global | awk '{sub("/.*","",$4); print $4}' | tr '\n' ' ')
  empty=$(mktemp -d)
  python3 -I -m http.server 18099 --bind 0.0.0.0 --directory "$empty" >/dev/null 2>&1 &
  local srv=$!
  # shellcheck disable=SC2064
  trap "kill $srv 2>/dev/null || true; rmdir '$empty'" EXIT
  curl -s -o /dev/null --noproxy '*' --retry 20 --retry-delay 1 --retry-connrefused http://127.0.0.1:18099/ || die "the test listener did not start"
  # The options of controller/runnerpool, with the light worker's size.
  # shellcheck disable=SC2016
  out=$(as_worker podman run --rm --name rp-verify --network slirp4netns:allow_host_loopback=false,enable_ipv6=false \
    --dns 1.1.1.1 --dns 8.8.8.8 --pids-limit=768 --shm-size=512m --init --cap-drop=all \
    --security-opt=no-new-privileges --security-opt=unmask=/proc/\* --security-opt=seccomp=$SECCOMP \
    --cpus=1 --memory=1024m --memory-swap=1024m -e ADDRS="$addr" $IMAGE /bin/bash -c '
      echo "memory=$(cat /sys/fs/cgroup/memory.max)"
      echo "cpu=$(cat /sys/fs/cgroup/cpu.max)"
      echo "caps=$(awk "/^CapEff/{print \$2}" /proc/self/status)"
      unshare -U true 2>/dev/null && echo userns=allowed || echo userns=denied
      for a in $ADDRS 10.0.2.2; do curl -s -o /dev/null -m 4 "http://$a:18099/" && echo "host=reached $a"; done
      test -x /opt/runner-template/bin/Runner.Listener && echo runner=present
      curl -s -o /dev/null -m 15 https://api.github.com/ && echo github=reached || echo github=unreachable') || die "the container did not run"
  want() { if grep -qx -- "$1" <<<"$out"; then echo "ok    $1"; else echo "FAIL  expected $1"; bad=1; fi; }
  want memory=1073741824
  want "cpu=100000 100000"
  want caps=0000000000000000
  want userns=denied
  want runner=present
  want github=reached
  if grep '^host=' <<<"$out"; then echo "FAIL  a worker reached this host"; bad=1; else echo "ok    this host is unreachable from a worker"; fi
  ! as_worker podman container exists rp-verify && echo "ok    container removed" || { echo "FAIL  container left"; bad=1; }
  [ $bad = 0 ] || die "verification failed"
}

case "${1:-}" in
  check)   load_conf "${2:?settings file}"; check ;;
  install) load_conf "${2:?settings file}"; install_host "${3:?path to the runnerpoold binary}" ;;
  verify)  verify ;;
  *) sed -n '2,9p' "$0"; exit 2 ;;
esac
