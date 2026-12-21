#!/bin/sh
# RunnerPool Phase 1E: build the microVM runner image from the CI container image, so the
# microVM and the container workers run exactly the same toolchain. Root, init mount ns.
# Runs at idle CPU and I/O priority so it does not disturb a benchmark in progress.
#
# Guest boot: /sbin/rp-runner-init overlays the read-only image with the per-VM scratch
# disk (vdc) and chroots into it; /sbin/rp-stage2 mounts the rest, reads the one-time secret
# drive (vdb), drops to the image's runner user (uid 2001) and runs Runner.Listener with the
# JIT config in its environment (never on a command line). Secret "TEST": no registration;
# toolchain and network checks instead. Secret "BENCH": no registration; runs rp-bench
# (controller/bench/rp-bench, installed at /usr/local/lib/runnerpool/rp-bench) as the runner
# user, then reports guest memory before and after dropping the page cache.
#
# The image also carries libeatmydata (Ubuntu 24.04's libeatmydata1, the image's release,
# pinned by SHA-256) at /usr/local/lib/rp/libeatmydata.so. It is inert unless the kernel
# argument rp.nosync=1 is set (RP_VM_NOSYNC=1 in the launcher): stage 2 then preloads it
# into the runner and every job process, so fsync, fdatasync, sync, syncfs, msync and
# sync_file_range return at once and O_SYNC/O_DSYNC are dropped. The scratch disk is
# destroyed after every job, so durability buys nothing there.
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
[ "${RP_NICE:-}" = 1 ] || exec env RP_NICE=1 nice -n 19 ionice -c3 "$0" "$@"
SRC=localhost/gh-runner-omnilink:2.339.0
IMG=/var/lib/runnerpool/vm/images; OUT=$IMG/runner-2.339.0.ext4
asu() { runuser -u rp-worker -- env XDG_RUNTIME_DIR=/run/user/2002 HOME=/home/rp-worker sh -c "cd ~ && $*"; }
T=$(mktemp -d /var/lib/runnerpool/vm/build.XXXXXX); R=$T/root; mkdir "$R"
trap 'rm -rf "$T"' EXIT
t0=$(date +%s)
cid=$(asu "podman create -q $SRC true" 2>/dev/null)
asu "podman export $cid" 2>/dev/null > "$T/rootfs.tar"; asu "podman rm -f $cid" >/dev/null 2>&1
tar -xpf "$T/rootfs.tar" -C "$R" --numeric-owner; rm -f "$T/rootfs.tar"
echo "exported and unpacked $(du -sh "$R" | cut -f1) in $(( $(date +%s) - t0 )) s"

mkdir -p "$R/mnt/s" "$R/mnt/root" "$R/runner"
echo "nameserver 1.1.1.1" > "$R/etc/resolv.conf.rp"; rm -f "$R/etc/resolv.conf"; mv "$R/etc/resolv.conf.rp" "$R/etc/resolv.conf"
echo rp-microvm > "$R/etc/hostname"
install -m 755 /usr/local/lib/runnerpool/rp-bench "$R/usr/local/bin/rp-bench"
EMD=libeatmydata1_131-1ubuntu1_amd64.deb
EMD_SHA=004e7374215af769f399cca6e4a0a45774b74f6dfe4f62e6e87411fe297843b1
curl -fsSL -o "$T/$EMD" "http://archive.ubuntu.com/ubuntu/pool/main/libe/libeatmydata/$EMD"
echo "$EMD_SHA  $T/$EMD" | sha256sum -c --quiet
mkdir "$T/emd"; dpkg-deb -x "$T/$EMD" "$T/emd"
install -D -m 644 "$T/emd/usr/lib/x86_64-linux-gnu/libeatmydata.so.1.3.0" "$R/usr/local/lib/rp/libeatmydata.so"
install -D -m 644 "$T/emd/usr/share/doc/libeatmydata1/copyright" "$R/usr/share/doc/libeatmydata1/copyright"
cat > "$R/sbin/rp-runner-init" <<'EOF'
#!/bin/sh
# Stage 1: writable overlay root on the per-VM scratch disk, then chroot into it.
mount -t proc proc /proc; mount -t devtmpfs dev /dev
mount -o nodev,nosuid /dev/vdc /mnt/s || { echo "RP-RUNNER scratch mount failed"; reboot -f; }
mkdir -p /mnt/s/upper /mnt/s/work
mount -t overlay overlay -o lowerdir=/,upperdir=/mnt/s/upper,workdir=/mnt/s/work /mnt/root || { echo "RP-RUNNER overlay failed"; reboot -f; }
mount --move /dev /mnt/root/dev; mount --move /proc /mnt/root/proc
# pivot_root, not a bare chroot: the kernel refuses unprivileged user namespaces (bubblewrap)
# to a process whose root is not its mount namespace's root.
mkdir -p /mnt/root/oldroot; cd /mnt/root && pivot_root . oldroot && exec chroot . /sbin/rp-stage2
echo "RP-RUNNER pivot_root failed"; reboot -f
EOF
cat > "$R/sbin/rp-stage2" <<'EOF'
#!/bin/sh
# Stage 2: mounts, one-time secret, drop to the runner user, run the listener (or checks).
umount -l /oldroot 2>/dev/null
mount -t sysfs sys /sys; mount -t cgroup2 cgroup2 /sys/fs/cgroup 2>/dev/null
mkdir -p /dev/pts /dev/shm; mount -t devpts devpts /dev/pts; mount -t tmpfs -o size=512m,mode=1777 tmpfs /dev/shm
mount -t tmpfs -o mode=1777 tmpfs /tmp
J=$(tr -d '\0' < /dev/vdb)
# Optional page-cache trim (kernel argument rp.trim_mb=N, set by the launcher): every 30 s,
# if the guest's page cache exceeds N MiB, drop clean cache. With the balloon's free page
# reporting the freed memory then goes back to the host. Off (0) unless the launcher sets it.
TRIM=$(sed -n 's/.*rp\.trim_mb=\([0-9]*\).*/\1/p' /proc/cmdline); TRIM=${TRIM:-0}
# Optional fsync skipping (kernel argument rp.nosync=1): see the header.
NOSYNC=0; grep -q 'rp\.nosync=1' /proc/cmdline && [ -r /usr/local/lib/rp/libeatmydata.so ] && NOSYNC=1
if [ "$TRIM" -gt 0 ]; then
  ( while sleep 30; do c=$(awk '/^Cached/{print int($2/1024)}' /proc/meminfo)
      [ "$c" -gt "$TRIM" ] && echo 1 > /proc/sys/vm/drop_caches; done ) &
fi
echo "RP-RUNNER stage2 uptime_s=$(cut -d' ' -f1 /proc/uptime) nproc=$(nproc) mem=$(awk '/MemTotal/{print $2}' /proc/meminfo)kB scratch_free=$(df -h / | awk 'NR==2{print $4}') trim_mb=$TRIM nosync=$NOSYNC"
cp -a /opt/runner-template/. /runner/ && chown -R 2001:2001 /runner /home/runner /opt/hostedtoolcache
ENVS="HOME=/home/runner PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin LANG=C.UTF-8 RUNNER_TOOL_CACHE=/opt/hostedtoolcache AGENT_TOOLSDIRECTORY=/opt/hostedtoolcache"
[ "$NOSYNC" = 1 ] && ENVS="$ENVS LD_PRELOAD=/usr/local/lib/rp/libeatmydata.so"
asrunner() { setpriv --reuid=2001 --regid=2001 --init-groups --no-new-privs env -i $ENVS "$@"; }
if [ "$J" = TEST ]; then
  unset J
  echo "RP-RUNNER uid as runner: $(asrunner id -u)"
  echo "RP-RUNNER bwrap: $(asrunner bwrap --unshare-all --die-with-parent --ro-bind / / true 2>&1 && echo ok)"
  echo "RP-RUNNER prlimit: $(command -v prlimit >/dev/null && echo present)"
  echo "RP-RUNNER python3: $(asrunner python3 --version 2>&1)"
  echo "RP-RUNNER runner: $(cd /runner && asrunner ./bin/Runner.Listener --version 2>&1)"
  echo "RP-RUNNER https github.com: $(asrunner curl -s -o /dev/null -w '%{http_code}' -m 10 https://api.github.com 2>&1)"
  echo "RP-RUNNER disk write as runner: $(asrunner sh -c 'dd if=/dev/zero of=/home/runner/probe bs=1M count=200 conv=fsync 2>&1 | tail -1')"
elif [ "$J" = BENCH ]; then
  unset J
  echo "RP-RUNNER uid as runner: $(asrunner id -u)"
  echo "RP-BENCH-ENV nosync=$NOSYNC preload=$(asrunner sh -c 'grep -c libeatmydata /proc/self/maps')"
  asrunner /usr/local/bin/rp-bench /home/runner/rp-bench
  mf() { awk '/MemFree/{f=$2} /^Cached/{c=$2} END{printf "free_mb=%d cached_mb=%d", f/1024, c/1024}' /proc/meminfo; }
  sleep 5; echo "RP-MEMCHECK before-drop $(mf)"
  sync; echo 3 > /proc/sys/vm/drop_caches
  sleep 10; echo "RP-MEMCHECK after-drop $(mf)"
  sleep 3   # let the launcher record the host side before power-off
else
  echo "RP-RUNNER starting listener"
  cd /runner && setpriv --reuid=2001 --regid=2001 --init-groups --no-new-privs env -i $ENVS ACTIONS_RUNNER_INPUT_JITCONFIG="$J" ./bin/Runner.Listener run
  echo "RP-RUNNER listener exit=$?"
fi
echo "RP-DONE uptime_s=$(cut -d' ' -f1 /proc/uptime)"
sync; reboot -f
EOF
chmod 755 "$R/sbin/rp-runner-init" "$R/sbin/rp-stage2"

size=$(( $(du -sm "$R" | cut -f1) * 13 / 10 + 256 ))
rm -f "$OUT.tmp"; truncate -s ${size}M "$OUT.tmp"
mkfs.ext4 -q -L rp-runner -d "$R" "$OUT.tmp"
mv "$OUT.tmp" "$OUT"; chown rp-vm:rp-vm "$OUT"; sha256sum "$OUT" | cut -d' ' -f1 > "$OUT.sha256"
echo "image $OUT: ${size} MiB, sha256 $(cut -c1-16 "$OUT.sha256"), total $(( $(date +%s) - t0 )) s"
