# Hosts

## Requirements

- A Linux host with `/dev/kvm` and an Intel CPU with a Broadwell core or a
  later one: Core from Broadwell to Panther Lake (Skylake, Kaby Lake, Coffee
  Lake, Comet Lake, Ice Lake, Tiger Lake, Rocket Lake, and the hybrid Alder
  Lake, Raptor Lake, Meteor Lake, Lunar Lake and Arrow Lake between), and Xeon
  from Broadwell (E5 and E7 v4, D-1500) to Granite Rapids. seedvm counts each
  kind of core's retired conditional branches by the event Intel's event lists
  give it; on a hybrid CPU, the kind `--cpu` names, performance or efficient
  core (a run on one kind is not the same run on the other). Four have been
  tested, in two pairs: an i7-8750H with a Xeon Platinum 8488C (Sapphire
  Rapids), and, in KubeVirt VMs, a Xeon E5-2609 v4 (Broadwell) with a Xeon
  Gold 6230 (Cascade Lake). In each pair a seed gives the same run on both,
  and a snapshot taken on one resumes on the other. `scripts/check.sh` is the
  test for another, and `scripts/remote.sh` compares it with this one. AMD is
  not supported yet. The host's KVM must offer every feature of the guest's CPU
  (see [The guest's CPU](#the-guests-cpu)). The host may be a virtual machine
  on such a CPU (see [In a virtual machine](#in-a-virtual-machine)), a
  KubeVirt VM for one (see [On KubeVirt](#on-kubevirt)).
- Permission to count guest kernel events (or CAP_PERFMON):

      sudo sysctl -w kernel.perf_event_paranoid=1

  and to read that count from user space with RDPMC, which Linux allows by
  default (`/sys/bus/event_source/devices/cpu/rdpmc` must not be 0).

- Rust via rustup (the toolchain and musl target are pinned in
  `rust-toolchain.toml`).
- For the guest kernel build: gcc, make, flex, bison, bc, libelf headers,
  binutils, curl and patch.
- For the root filesystem and for imported container images: e2fsprogs 1.47.1
  or later (its `mke2fs` must be able to read a tarball, which needs
  libarchive); `rootfs/build.sh` also needs curl and GNU tar, and fetching a
  container image needs skopeo.
- For `seedvm gdb`: gdb (tested with 18.1).

Nothing else needs root. `seedvm doctor` checks the host (see
[Checking a host](#checking-a-host)).

## Checking a host

    target/release/seedvm doctor

checks that this host can run seedvm: `/dev/kvm` and the KVM features seedvm
uses (every feature of the guest's CPU among them), the CPU model and the core a run goes on (`--cpu` for a run, else the
one seedvm starts on), that this process may count the guest's branches
(`kernel.perf_event_paranoid` at 1 or less, or CAP_PERFMON) and read the count
from user space (RDPMC), the guest kernel and initramfs a run would use
(installed, or `--kernel` and `--initramfs`; the kernel must carry the
current patches), and free memory (under a cgroup limit, the group's) for a
guest of `--memory MIB`. Each line is `ok` or `FAIL`, and a failure names the
command or setting that fixes it. `--result FILE` writes the same as JSON:

    {"ok": false, "checks": [{"name": "counter", "ok": false,
      "detail": "perf_event_open(...); kernel.perf_event_paranoid is 2, ...",
      "fix": "sudo sysctl -w kernel.perf_event_paranoid=1, or ..."}, ...]}

The exit code is 0 when every check passes and 2 otherwise. `run` and
`resume` make the same checks before they start (a resume all but the
initramfs and memory ones, which its snapshot settles) and stop at the first
failure with the same words, as an error. In a virtual machine, the `cpu`
check says so, and what fixes a failure there is the VM's definition.

## The guest's CPU

The guest sees a CPU of seedvm's own, the same on every host: an Intel CPU
with the i7-8750H's family, model and stepping (6, 0x9e, 10) and its caches
and TLBs, with the x86-64-v3 features (AVX2, BMI1 and BMI2, FMA, MOVBE and
the rest) and those Intel processors add from Broadwell on (ADX, SMAP and
PREFETCHW); `vmm/src/cpuid.rs` lists every one. It has 39 physical address
bits, nothing Skylake added (CLFLUSHOPT, XSAVEC and XSAVES), no AVX-512,
TSX, MPX or speculation controls, and nothing that would show the guest host
time, host randomness or the host's counters (no TSC, RDRAND or PMU).

Programs act on what CPUID says: the kernel patches itself by it, and glibc
picks its string functions and sizes its copies by it. Each choice changes
how many branches a program takes, and virtual time counts branches, so with
the host's CPUID a seed's run would depend on the host's CPU model, its
microcode and any hypervisor in between. With seedvm's it does not: in a VM
on the i7-8750H that shows seedvm another CPU (QEMU's Skylake-Client-v4
model, see [In a virtual machine](#in-a-virtual-machine)), a seed gives the
run it gives on the machine, and their snapshots are byte-identical.

A host whose KVM cannot offer one of these features is refused, and the
doctor's `kvm` check names each one it lacks. Different physical CPUs were
seen to give the same run (see [Requirements](#requirements)). The guest's
instructions still run on the host's CPU, so results the architecture leaves
undefined (some flags after some instructions) are the host's.

A result's `instructions` is the exception: it is the host CPU's own count,
which nothing in a run depends on, and Broadwell's is a few off, differently
each time (Intel's erratum BDF46 on the Xeon E5 v4, which has no fix). The
test scripts report it and do not compare it, and no snapshot holds it.

## In a virtual machine

seedvm runs in a KVM guest as it does on the machine under it. Nested
virtualization gives the guest `/dev/kvm`, and the guest's virtual PMU counts
the inner guest's branches exactly as the machine's does. A seed gives the
same run in both (the same trace, console, memory and disk), and a snapshot
taken in one resumes in the other. `scripts/nested.sh` checks that on a
machine: it boots the machine's own kernel as a VM and compares.

The simplest is to give the VM its host's CPU:

| Where | Setting |
|---|---|
| QEMU | `-cpu host` |
| libvirt | `<cpu mode='host-passthrough'/>` |
| KubeVirt | `spec.domain.cpu.model: host-passthrough` |

A named model comes without a PMU or VT-x, and may lack features of the
guest's CPU (see [The guest's CPU](#the-guests-cpu)). seedvm picks its branch
event by the CPU model the VM shows, so a named model must also be of the
host's generation (a Skylake model on a Skylake host): on another, the event
counts something else. QEMU can add what is missing: on the tested machine, `-cpu Skylake-Client-v4,pmu=on,+vmx,+ss,+zero-fcs-fds,+clflushopt,+pdpe1gb`
works. KubeVirt's default (`host-model`) is a named model, KubeVirt has no
setting that adds a PMU, and it takes the PMU from a realtime VM
(`spec.domain.cpu.realtime`). The host needs a CPU seedvm supports and a
KVM that runs nested guests (`/sys/module/kvm_intel/parameters/nested` reads
`Y`) with its PMU support on (`kvm.enable_pmu`, the default). In the VM
seedvm needs what it needs on a machine, and `seedvm doctor` names what is
missing, the VM's setting included. [On KubeVirt](#on-kubevirt) has a VM
definition and the steps.

What was compared with the machine under it is a QEMU guest on the i7-8750H
with Linux 7.3 at both levels, once with `-cpu host` and once with the named
model above (`NESTED_QEMU_CPU` in `scripts/nested.sh`). The guest's CPU is
seedvm's whatever CPU the VM has, so both gave the machine's run. KubeVirt VMs
were compared with each other. seedvm cannot see a counter the host took away from
the VM (on a machine it can, and stops). Runs that disagree show it:
`explore --repeat 2` lists them as `nondeterministic`.

A run costs more in a VM. Every return from the guest to seedvm passes
through the hypervisor below, and on a CPU without VMCS shadowing (the
tested one) so does every field of guest state KVM reads. Measured on the
i7-8750H, the built-in experiment (`seedvm.scale=1`: 44,497 exits and 63
exact stops in 0.6 virtual seconds):

| | On the machine | In a VM on it |
|---|---|---|
| A guest exit | about 6 µs | about 45 µs |
| An exact stop (60 leaps and 9 single-steps) | 0.6 ms | 4.3 ms |
| The whole run | 0.9 s | 5.9 s |

So what costs time in a VM is exits, and a stop costs as much as a hundred
of them: a guest that computes for long stretches without exits stops at most
of its timer deadlines (see [Limitations](internals.md#limitations)), and `--timer-slack` trades how
late a timer may fire for how many of them stop it.

Runs do not slow each other: `explore` gives each a CPU of its own, and four
at once on a 4-CPU VM took the time of one. The Python example under
[For scripts and agents](finding-bugs.md#for-scripts-and-agents), in a 512 MiB guest:

| | On the machine | In a 4-CPU VM on it |
|---|---|---|
| One run | 0.31 s | 1.3 s |
| Four seeds, one at a time | 1.25 s | 5.1 s |
| Four seeds, four at once | 0.35 s | 1.4 s |
| Memory a run held at its peak | 62 MiB | 62 MiB |

So a VM for seedvm wants one CPU for each run at once, and dedicated ones
(`spec.domain.cpu.dedicatedCpuPlacement` on KubeVirt) if runs should take the
same time each time; their results do not depend on it. A run holds only the
memory its guest touches, but `explore` counts on the whole of `--memory`
and 256 MiB more for each run at once, within the memory limit of the
container it is in, and starts fewer runs at once if that does not fit. A
guest given no more memory than it needs lets more run at once.

### On KubeVirt

What the cluster must have: nodes with a CPU seedvm supports, whose KVM runs
nested guests and has its PMU support on (above; both are settings of the
node, not of the VM), and for the manifest below the Containerized Data
Importer, which makes the root disk. `seedvm doctor` in the VM says what is
missing. The manifest was run on KubeVirt 1.9.1.

```yaml
apiVersion: kubevirt.io/v1
kind: VirtualMachine
metadata:
  name: seedvm
spec:
  runStrategy: Always
  dataVolumeTemplates:
    - metadata:
        name: seedvm-root
      spec:
        source:
          registry:
            url: docker://quay.io/containerdisks/ubuntu:24.04
        storage:
          resources:
            requests:
              storage: 20Gi
  template:
    spec:
      domain:
        cpu:
          model: host-passthrough
          cores: 4
        memory:
          guest: 8Gi
        devices:
          disks:
            - name: root
              disk:
                bus: virtio
            - name: cloud-init
              disk:
                bus: virtio
          interfaces:
            - name: default
              masquerade: {}
      networks:
        - name: default
          pod: {}
      volumes:
        - name: root
          dataVolume:
            name: seedvm-root
        - name: cloud-init
          cloudInitNoCloud:
            userData: |
              #cloud-config
              ssh_authorized_keys:
                - YOUR_SSH_PUBLIC_KEY
              packages: [jq]
              write_files:
                - path: /etc/sysctl.d/60-seedvm.conf
                  content: |
                    kernel.perf_event_paranoid=1
              runcmd:
                - sysctl -p /etc/sysctl.d/60-seedvm.conf
                - usermod -aG kvm ubuntu
```

The test scripts pin their runs to CPU 2, so the VM needs three CPUs or more.
With less memory `explore` runs fewer guests at once; 4 GiB is enough for one
of the largest the scripts start. seedvm is built elsewhere and copied in, so
the VM's glibc must be 2.39 or later: Ubuntu 24.04 has it, RHEL 9 and its kin
do not.

`virtctl` (of the cluster's version) reaches the VM without an address of its
own. In `~/.ssh/config`, with the VM's namespace:

    Host seedvm-vm
        User ubuntu
        StrictHostKeyChecking accept-new
        ProxyCommand virtctl port-forward --stdio=true vm/seedvm/NAMESPACE 22

Then, with the VMM, the guest and the root image built here (see
[the quick start](../README.md#quick-start), and `rootfs/build.sh`):

    ssh seedvm-vm cloud-init status --wait    # the packages and settings above are in place
    scripts/remote.sh seedvm-vm quick         # the doctor, and one seed here and there
    scripts/remote.sh seedvm-vm               # the acceptance scripts there too

`quick` does without the root image. The verdicts are in
`out/remote/report.txt`. For the soak, see [Tests](internals.md#tests).
