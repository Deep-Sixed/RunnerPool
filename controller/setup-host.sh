#!/bin/sh
# RunnerPool Phase 1B host setup, inside the WSL distro that already hosts the production
# runner. Idempotent. Run as root in the init mount namespace (nsenter --target 1 --mount).
# Touches nothing of the production runner's (user, registration, credentials, unit).
#
# - user rp-worker (uid 2002), its own subuid range and a 40 GiB loop-mounted home (disk quota);
# - outbound rules for uid 2002 (container workers) and uid 2003 (microVM workers' slirp4netns
#   uplink, see firecracker/setup-firecracker.sh), identical to the production runner's;
# - aggregate cap for all test workers on user@2002.service (CPU 600%, 12 GiB, no swap):
#   rootless Podman puts every container of rp-worker under that unit, not under the
#   transient units in runnerpool.slice (which hold only the podman client processes);
# - a copy of the production image, loaded into rp-worker's own image store.
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
U=rp-worker; UID_=2002; SUB=165536
command -v jq >/dev/null || { apt-get update -qq && apt-get install -y -qq jq >/dev/null; }
command -v bc >/dev/null || apt-get install -y -qq bc >/dev/null

getent group $U >/dev/null || groupadd -g $UID_ $U
id $U >/dev/null 2>&1 || useradd -u $UID_ -g $UID_ -M -d /home/$U -s /usr/sbin/nologin $U
grep -q "^$U:" /etc/subuid || echo "$U:$SUB:65536" >> /etc/subuid
grep -q "^$U:" /etc/subgid || echo "$U:$SUB:65536" >> /etc/subgid

install -d -m 755 /var/lib/runnerpool
IMG=/var/lib/runnerpool/$U-home.img
if [ ! -f $IMG ]; then truncate -s 40G $IMG; mkfs.ext4 -q -L rp-worker-home $IMG; fi
grep -q "$IMG" /etc/fstab || echo "$IMG /home/$U ext4 loop,nodev,nosuid 0 2" >> /etc/fstab
install -d -m 700 /home/$U
mountpoint -q /home/$U || mount /home/$U
chown $U:$U /home/$U; chmod 700 /home/$U
install -d -o $U -g $U -m 700 /home/$U/.config /home/$U/.config/containers
printf '[network]\ndefault_rootless_network_cmd = "slirp4netns"\n' > /home/$U/.config/containers/containers.conf
chown $U:$U /home/$U/.config/containers/containers.conf
loginctl enable-linger $U

install -d -m 755 /etc/runnerpool
cat > /etc/runnerpool/egress.nft <<'EOF'
# Outbound rules for RunnerPool test workers (uid 2002: container workers, uid 2003: microVM
# slirp4netns); same policy as the production runner's: public hosts only, no
# local/LAN/Tailscale (CGNAT)/IPv6. runnerpool-fc-runner refuses to start a microVM unless
# the live table covers uid 2003.
add table inet runnerpool
flush table inet runnerpool
add chain inet runnerpool output { type filter hook output priority 0; policy accept; }
add rule inet runnerpool output meta skuid { 2002, 2003 } fib daddr type local counter reject
add rule inet runnerpool output meta skuid { 2002, 2003 } ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 } counter reject
add rule inet runnerpool output meta skuid { 2002, 2003 } meta nfproto ipv6 counter reject
EOF
cat > /etc/systemd/system/runnerpool-egress.service <<'EOF'
[Unit]
Description=RunnerPool test-worker outbound rules
Before=network-online.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f /etc/runnerpool/egress.nft
[Install]
WantedBy=multi-user.target
EOF
cat > /etc/systemd/system/runnerpool.slice <<'EOF'
[Unit]
Description=RunnerPool test workers (aggregate limit)
[Slice]
CPUQuota=600%
MemoryMax=12G
MemorySwapMax=0
TasksMax=4096
EOF
systemctl daemon-reload
systemctl enable --now runnerpool-egress.service >/dev/null
# The limit that actually binds the containers (persists in /etc/systemd/system.control).
systemctl set-property user@$UID_.service CPUQuota=600% MemoryMax=12G MemorySwapMax=0 TasksMax=4096

# Copy the production image into rp-worker's store (read-only use of the production store).
asu() { u=$1; id=$(id -u $u); shift; runuser -u $u -- env XDG_RUNTIME_DIR=/run/user/$id HOME=$(getent passwd $u | cut -d: -f6) sh -c "cd ~ && $*"; }
IMAGE=localhost/gh-runner-omnilink:2.339.0
systemctl start user@$UID_.service
if ! asu $U "podman image exists $IMAGE" 2>/dev/null; then
  X=/var/lib/runnerpool/xfer; T=$X/image.tar
  install -d -o gh-runner -g gh-runner -m 755 $X; rm -f $T
  asu gh-runner "podman save -q -o $T $IMAGE" 2>&1 | grep -v level=warning || true
  chmod 644 $T
  asu $U "podman load -q -i $T" 2>&1 | grep -v level=warning || true
  rm -rf $X
fi
echo "--- result"
id $U; df -h /home/$U | tail -1
nft list table inet runnerpool | grep -c reject | sed 's/^/reject rules: /'
systemctl show user@$UID_.service -p CPUQuotaPerSecUSec -p MemoryMax -p MemorySwapMax
asu $U "podman images --format '{{.Repository}}:{{.Tag}} {{.ID}}'" 2>&1 | grep -v level=warning
