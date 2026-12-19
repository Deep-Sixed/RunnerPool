#!/bin/sh
# RunnerPool Phase 1E: Firecracker microVM prototype setup (idempotent, root, init mount ns).
# - user rp-vm (uid 2003, group kvm), separate from the production and container-worker users;
# - Firecracker v1.18.0 release, checksum-verified, under /opt/runnerpool/firecracker;
# - guest kernel and Ubuntu rootfs from Firecracker's CI artifacts (no published checksums:
#   their SHA-256 is recorded on first download and checked afterwards);
# - a probe rootfs copy whose /sbin/rp-init prints boot time and a CPU benchmark, then reboots
#   (with reboot=k, Firecracker exits when the guest reboots).
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
FCV=v1.18.0; ARCH=x86_64
OPT=/opt/runnerpool/firecracker/$FCV; IMG=/var/lib/runnerpool/vm/images
getent group rp-vm >/dev/null || groupadd -g 2003 rp-vm
id rp-vm >/dev/null 2>&1 || useradd -u 2003 -g 2003 -G kvm -M -d /var/lib/runnerpool/vm -s /usr/sbin/nologin rp-vm
install -d -m 755 /opt/runnerpool/firecracker "$OPT"; install -d -o rp-vm -g rp-vm -m 750 /var/lib/runnerpool/vm "$IMG"

if [ ! -x "$OPT/firecracker" ]; then
  T=$(mktemp -d); cd "$T"
  base=https://github.com/firecracker-microvm/firecracker/releases/download/$FCV
  curl -fsSLO "$base/firecracker-$FCV-$ARCH.tgz"; curl -fsSLO "$base/firecracker-$FCV-$ARCH.tgz.sha256.txt"
  sha256sum -c "firecracker-$FCV-$ARCH.tgz.sha256.txt"
  tar -xzf "firecracker-$FCV-$ARCH.tgz"
  install -m 755 "release-$FCV-$ARCH/firecracker-$FCV-$ARCH" "$OPT/firecracker"
  install -m 755 "release-$FCV-$ARCH/jailer-$FCV-$ARCH" "$OPT/jailer"
  cd /; rm -rf "$T"
fi
"$OPT/firecracker" --version | head -1

# Guest artifacts: prefer this release's CI prefix, fall back to v1.10.
pick() { curl -fsS "http://spec.ccfc.min.s3.amazonaws.com/?prefix=firecracker-ci/$1/$ARCH/&list-type=2" |
         grep -oE "firecracker-ci/$1/$ARCH/$2" | sort -V | tail -1; }
for ci in v1.18 v1.17 v1.16 v1.15 v1.14 v1.13 v1.12 v1.11 v1.10; do
  k=$(pick $ci 'vmlinux-6\.1\.[0-9]+'); r=$(pick $ci 'ubuntu-[0-9.]+\.ext4')
  [ -n "$k" ] && [ -n "$r" ] && break
done
echo "CI artifacts: $k $r"
for key in "$k" "$r"; do
  f="$IMG/$(basename "$key")"
  [ -f "$f" ] || curl -fsSL -o "$f" "https://s3.amazonaws.com/spec.ccfc.min/$key"
  [ -f "$f.sha256" ] || sha256sum "$f" | cut -d' ' -f1 > "$f.sha256"
  [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$(cat "$f.sha256")" ] || { echo "checksum changed: $f"; exit 1; }
  echo "$(basename "$f") $(du -h "$f" | cut -f1) sha256=$(cut -c1-16 "$f.sha256")"
done
ln -sfn "$(basename "$k")" "$IMG/vmlinux"; ln -sfn "$(basename "$r")" "$IMG/rootfs-base.ext4"

# Probe rootfs: a copy with /sbin/rp-init.
P=$IMG/rootfs-probe.ext4
if [ ! -f "$P" ]; then
  cp --sparse=always "$IMG/rootfs-base.ext4" "$P.tmp"
  M=$(mktemp -d); mount -o loop "$P.tmp" "$M"
  cat > "$M/sbin/rp-init" <<'EOF'
#!/bin/sh
mount -t proc proc /proc 2>/dev/null; mount -t sysfs sys /sys 2>/dev/null
echo "RP-INIT uptime_s=$(cut -d' ' -f1 /proc/uptime)"
echo "RP-GUEST nproc=$(nproc) $(grep MemTotal /proc/meminfo | tr -s ' ') kernel=$(uname -r)"
s=$(date +%s%N); head -c 268435456 /dev/zero | sha256sum >/dev/null; e=$(date +%s%N)
echo "RP-BENCH sha256_256MiB_ms=$(( (e - s) / 1000000 ))"
echo "RP-DONE uptime_s=$(cut -d' ' -f1 /proc/uptime)"
reboot -f
EOF
  chmod 755 "$M/sbin/rp-init"; umount "$M"; rmdir "$M"
  mv "$P.tmp" "$P"
fi
chown -R rp-vm:rp-vm "$IMG"
# The microVM uplink runs as uid 2003; setup-host.sh's egress rules must cover it.
if nft list table inet runnerpool 2>/dev/null | grep -q 'skuid { 2002, 2003 }'; then
  echo "egress rules cover uid 2003"
else
  echo "WARNING: egress table inet runnerpool does not cover uid 2003; run setup-host.sh (microVMs will refuse to start)"
fi
echo "setup done"
