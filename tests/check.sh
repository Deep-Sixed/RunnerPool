#!/bin/bash
# Static checks for RunnerPool's shell scripts and security invariants. Needs bash, sh, the
# ShellCheck tool, grep and awk; no host, no network. Run from the repository root:
#   tests/check.sh
set -uo pipefail
cd "$(dirname "$0")/.."
fail=0
ok()  { printf 'ok    %s\n' "$*"; }
bad() { printf 'FAIL  %s\n' "$*"; fail=1; }

# 1. Syntax: every script, plus the guest scripts embedded in build-runner-image.sh.
mapfile -t scripts < <(grep -rlE '^#!/bin/(ba)?sh' controller tests)
for f in "${scripts[@]}"; do
  case "$(head -1 "$f")" in *bash*) sh=bash ;; *) sh=sh ;; esac
  if $sh -n "$f" 2>/dev/null; then ok "syntax $f"; else bad "syntax $f"; fi
done
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
for g in rp-runner-init rp-stage2; do
  awk -v g="$g" '$0 ~ "cat > \"\\$R/sbin/" g "\" <<" {f=1; next} f && /^EOF$/ {exit} f' \
    controller/firecracker/build-runner-image.sh > "$tmp/$g"
  if [ -s "$tmp/$g" ] && sh -n "$tmp/$g"; then ok "syntax embedded $g"; else bad "syntax embedded $g"; fi
done

# 2. ShellCheck at error level.
if command -v shellcheck >/dev/null; then
  for f in "${scripts[@]}"; do
    if shellcheck -S error "$f" >/dev/null; then ok "shellcheck $f"; else bad "shellcheck $f"; shellcheck -S error "$f"; fi
  done
else bad "shellcheck not installed"; fi

# 3. Egress rules cover every worker uid. Container workers run as uid 2002; the microVM's
#    only uplink, slirp4netns, runs as uid 2003.
nft=$(awk '/cat > \/etc\/runnerpool\/egress.nft/{f=1; next} f && /^EOF$/{exit} f' controller/setup-host.sh)
rules=$(grep -c 'reject' <<<"$nft")
[ "$rules" -eq 3 ] && ok "egress.nft has 3 reject rules" || bad "egress.nft has $rules reject rules, expected 3"
for uid in 2002 2003; do
  n=$(grep -cE "skuid (\{[^}]*\b$uid\b[^}]*\}|$uid) .*reject" <<<"$nft")
  [ "$n" -eq 3 ] && ok "egress rules cover uid $uid" || bad "egress rules cover uid $uid in $n of 3 rules"
done
for cidr in 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.168.0.0/16; do
  grep -q "$cidr" <<<"$nft" && ok "egress blocks $cidr" || bad "egress does not block $cidr"
done
grep -q 'nfproto ipv6 counter reject' <<<"$nft" && ok "egress blocks IPv6" || bad "egress does not block IPv6"
grep -q 'fib daddr type local counter reject' <<<"$nft" && ok "egress blocks host-local addresses" || bad "egress does not block host-local addresses"

# 4. The uids the egress rules name are the ones the workers really use.
grep -q 'U=rp-worker; UID_=2002' controller/setup-host.sh && ok "container workers are uid 2002" || bad "container worker uid changed"
grep -q 'useradd -u 2003' controller/firecracker/setup-firecracker.sh && ok "rp-vm is uid 2003" || bad "rp-vm uid changed"
grep -q 'runuser -u rp-vm -- slirp4netns' controller/firecracker/runnerpool-fc-runner && ok "microVM uplink runs as rp-vm" || bad "microVM uplink no longer runs as rp-vm"
grep -q -- '--uid 2003 --gid 2003' controller/firecracker/runnerpool-fc-runner && ok "jailer drops to uid 2003" || bad "jailer uid changed"

# 5. The launcher fails closed when the live rules do not cover uid 2003.
grep -q 'refused: egress table inet runnerpool does not cover uid 2003' controller/firecracker/runnerpool-fc-runner &&
  ok "launcher refuses without uid-2003 egress rules" || bad "launcher no longer checks uid-2003 egress rules"

# 6. Credentials stay off command lines: no JIT config passed as an argument.
if grep -nE '(--jitconfig|Runner.Listener run --)' controller/runnerpool controller/firecracker/* controller/colab/* | grep -v '^\s*#'; then
  bad "JIT config passed on a command line"; else ok "no JIT config on a command line"; fi

# 6b. Colab worker helper and its generated remote Python script compile cleanly with stdlib python3.
if python3 -B -c "
import importlib.machinery, importlib.util, py_compile
py_compile.compile('controller/colab/runnerpool-colab-worker', cfile='$tmp/colab-worker.pyc', doraise=True)
loader = importlib.machinery.SourceFileLoader('colab_worker', 'controller/colab/runnerpool-colab-worker')
spec = importlib.util.spec_from_loader('colab_worker', loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)
for mw in (1, 2):
    code = mod.build_remote_worker_script('rp-w1', '2.339.1', 'ZmFrZQ==', mw)
    compile(code, f'<remote-{mw}>', 'exec')
"; then
  ok "syntax controller/colab/runnerpool-colab-worker (host + remote)"
else
  bad "syntax controller/colab/runnerpool-colab-worker (host + remote)"
fi

# 7. Both controller and legacy Bash JIT registrations carry the configured capability labels.
grep -q '"labels": labels' controller/runnerpoold/src/forge.rs && ok "Rust JIT registrations carry configured labels" || bad "Rust JIT label registration changed"
grep -q 'RUNNER_CAPABILITIES' controller/runnerpool && ok "Bash JIT registrations carry configured capabilities" || bad "Bash capability registration changed"
grep -qx ': "${RUNNER_CAPABILITIES:=}"' controller/runnerpool && ok "extra runner labels are opt-in" || bad "extra runner labels on by default"
grep -q 'start_container "\$name" "\$jit" "\$cpus" "\$memory_mib"' controller/runnerpool &&
  ok "controller CPU and memory commitments reach container launcher" || bad "container resource commitments are not passed"
grep -q 'runnerpool-fc-runner jit "\$cpus" "\$guest_mib"' controller/runnerpool &&
  ok "controller CPU and memory commitments reach VM launcher" || bad "VM resource commitments are not passed"

# 8. Example config parses as shell.
bash -n controller/runnerpool.conf.example && ok "runnerpool.conf.example parses" || bad "runnerpool.conf.example"

[ $fail = 0 ] && echo "all checks passed" || { echo "checks FAILED"; exit 1; }
