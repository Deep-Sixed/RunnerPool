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

# 6b. Colab worker helper and its generated remote Python script compile cleanly with stdlib python3,
# and its stdlib RFC 6455 WebSocket keep-alive handles ping/pong frames cleanly.
if python3 -B -c "
import base64, hashlib, importlib.machinery, importlib.util, py_compile, socket, threading
py_compile.compile('controller/colab/runnerpool-colab-worker', cfile='$tmp/colab-worker.pyc', doraise=True)
loader = importlib.machinery.SourceFileLoader('colab_worker', 'controller/colab/runnerpool-colab-worker')
spec = importlib.util.spec_from_loader('colab_worker', loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)
assert mod.WS_KEEPALIVE_INTERVAL_S == 30.0
for mw in (1, 2):
    code = mod.build_remote_worker_script('rp-w1', '2.339.1', 'ZmFrZQ==', mw)
    compile(code, f'<remote-{mw}>', 'exec')
compile(mod.build_remote_job_script('ZmFrZQ==', 'a b.py', ['--x', '\x27 {}'], 2100), '<remote-job>', 'exec')

srv = socket.socket()
srv.bind(('127.0.0.1', 0))
srv.listen(1)
port = srv.getsockname()[1]
seen_ping = []

def serve():
    conn, _ = srv.accept()
    try:
        req = b''
        while b'\r\n\r\n' not in req:
            req += conn.recv(4096)
        key = [l.split(':', 1)[1].strip() for l in req.decode().split('\r\n') if l.lower().startswith('sec-websocket-key:')][0]
        acc = base64.b64encode(hashlib.sha1((key + mod.WS_GUID).encode()).digest()).decode()
        conn.sendall(f'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n'.encode())
        # Read client ping frame (FIN=1, opcode=0x9, masked) and reply with pong (0xA) + text frame (0x1).
        b1, b2 = conn.recv(2)
        ln = b2 & 0x7F
        mask = conn.recv(4)
        payload = bytes(b ^ mask[i & 3] for i, b in enumerate(conn.recv(ln)))
        seen_ping.append((b1 & 0x0F, payload))
        conn.sendall(bytes([0x8A, len(payload)]) + payload)
        msg = b'ok'
        conn.sendall(bytes([0x81, len(msg)]) + msg)
    finally:
        conn.close()
        srv.close()

t = threading.Thread(target=serve, daemon=True)
t.start()
ws = mod.SimpleWebSocket.connect(f'ws://127.0.0.1:{port}/test', {})
try:
    ws.send_ping(b'rp')
    assert ws.recv_text(timeout=2.0) == 'ok'
    assert ws.pong_seen is True
finally:
    ws.close()
t.join(timeout=2.0)
assert seen_ping == [(0x9, b'rp')], seen_ping
"; then
  ok "syntax & WebSocket keep-alive controller/colab/runnerpool-colab-worker"
else
  bad "syntax & WebSocket keep-alive controller/colab/runnerpool-colab-worker"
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

# 9. The MCP interface only reads: its code calls nothing that starts, stops or changes a worker.
if sed '/^#\[cfg(test)\]/,$d' controller/runnerpoold/src/mcp.rs controller/runnerpoold/src/status.rs |
  grep -nE '\.(register|delete_runner|launch|stop|reset_failed|record_colab_throttle|drain_colab_runtime|tick|apply)\(|lock_(instance|host_launcher)|fs::(write|remove|create|rename)|OpenOptions'; then
  bad "the MCP interface can change something"; else ok "the MCP interface only reads"; fi

# 10. The small-host profile: worker uid, outbound rules, launcher paths and sandboxing agree.
sh=controller/small-host
grep -qx 'U=rp-worker; ID=2002; IMAGE=localhost/rp-light:2.339.0' $sh/setup.sh && ok "small host: workers are uid 2002" || bad "small host: worker uid changed"
n=$(grep -cE '^add rule .* skuid 2002 .*reject$' $sh/egress.nft.in)
[ "$n" -eq 4 ] && ok "small host: 4 reject rules for uid 2002" || bad "small host: $n reject rules for uid 2002, expected 4"
for cidr in 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.168.0.0/16 @DENY@; do
  grep -q -- "$cidr" $sh/egress.nft.in && ok "small host: egress blocks $cidr" || bad "small host: egress does not block $cidr"
done
if grep -vE '^#' $sh/egress.nft.in | grep -qvE '^(add|flush) (table|chain|rule) inet runnerpool'; then
  bad "small host: egress rules touch another table"; else ok "small host: egress rules touch only their own table"; fi
for f in runnerpoold.service rp-c.conf rp-await.conf; do
  n=$(grep -cxE 'CapabilityBoundingSet=|NoNewPrivileges=yes|ProtectSystem=strict|ProtectHome=yes' $sh/$f)
  [ "$n" -eq 4 ] && ok "small host: $f is sandboxed" || bad "small host: $f lost sandboxing"
done
if grep -vE '^[[:space:]]*#' $sh/setup.sh | grep -qE 'systemctl (enable|start|restart)[^|]*runnerpoold'; then
  bad "small host: setup starts the controller"; else ok "small host: setup does not start the controller"; fi
grep -q 'seccomp=/etc/gh-runner/omnilink-seccomp.json' controller/runnerpool && grep -q '^SECCOMP=/etc/gh-runner/omnilink-seccomp.json' $sh/setup.sh &&
  ok "small host: seccomp path matches the launcher" || bad "small host: seccomp path differs from the launcher"

[ $fail = 0 ] && echo "all checks passed" || { echo "checks FAILED"; exit 1; }
