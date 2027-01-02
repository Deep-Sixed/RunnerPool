# Podman's default seccomp profile, without the calls that create namespaces, mount file systems
# or reach kernel keys, BPF and perf. A light job needs none of them. The worker has no
# capabilities, so rules that apply only with a capability are left as they are.
def dropped: ["bpf", "clone", "clone3", "fsconfig", "fsmount", "fsopen", "fspick", "keyctl", "mount",
  "mount_setattr", "move_mount", "open_tree", "perf_event_open", "pivot_root", "setns", "umount",
  "umount2", "unshare", "userfaultfd"];
if .defaultAction != "SCMP_ACT_ERRNO" then error("unexpected default profile") else . end
| .syscalls |= (map(
    if .action == "SCMP_ACT_ALLOW" and ((.includes.caps // []) | length) == 0 then .names -= dropped else . end)
  | map(select(.names | length > 0)))
# clone without any CLONE_NEW* flag; clone3 hides its flags, so libc is told to fall back to clone.
| .syscalls += [
    {names: ["clone"], action: "SCMP_ACT_ALLOW",
     args: [{index: 0, value: 2114060288, valueTwo: 0, op: "SCMP_CMP_MASKED_EQ"}]},
    {names: ["clone3"], action: "SCMP_ACT_ERRNO", errnoRet: 38}]
