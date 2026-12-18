// SPDX-License-Identifier: GPL-2.0
//! kernel.config: the Kconfig fragment derived from the facts.

use std::collections::BTreeSet;

use super::json::Json;
use super::py;
use super::unit::Service;

// Mitigations that default to on in arch/x86/Kconfig (Linux 6.18), minus
// VMSCAPE, which only applies to a KVM host.
const X86_MITIGATIONS: &str = "
PAGE_TABLE_ISOLATION RETPOLINE RETHUNK UNRET_ENTRY CALL_DEPTH_TRACKING
IBPB_ENTRY IBRS_ENTRY SRSO GDS RFDS SPECTRE_BHI MDS TAA MMIO_STALE_DATA L1TF
RETBLEED SPECTRE_V1 SPECTRE_V2 SRBDS SSB ITS TSA
";

// Kernel features a program reaches through arguments, not through a system
// call of their own (a clone flag, an fcntl command, a socket family, a path).
// Kept for every closure until argument-level facts decide them.
const SYSCALL_SURFACE: &str = "
POSIX_TIMERS FILE_LOCKING DNOTIFY SECCOMP
NAMESPACES UTS_NS IPC_NS USER_NS PID_NS NET_NS TIME_NS
SECURITY X86_VSYSCALL_EMULATION ELF_CORE COREDUMP
UNIX PACKET UNIX98_PTYS TMPFS_XATTR TMPFS_POSIX_ACL
";

// Kernel features that exist only to serve particular system calls: built in
// when the closure's programs can make one of them.
const SYSCALL_GATES: [(&str, &str); 28] = [
    ("FUTEX", "futex set_robust_list get_robust_list futex_waitv futex_wake futex_wait futex_requeue"),
    ("FUTEX_PI", "futex set_robust_list get_robust_list"),
    ("EPOLL", "epoll_create epoll_create1 epoll_ctl epoll_wait epoll_pwait epoll_pwait2"),
    ("EVENTFD", "eventfd eventfd2"),
    ("SIGNALFD", "signalfd signalfd4"),
    ("TIMERFD", "timerfd_create timerfd_settime timerfd_gettime"),
    ("AIO", "io_setup io_destroy io_submit io_cancel io_getevents io_pgetevents"),
    ("IO_URING", "io_uring_setup io_uring_enter io_uring_register"),
    ("ADVISE_SYSCALLS", "madvise fadvise64 process_madvise"),
    ("MEMBARRIER", "membarrier"),
    ("RSEQ", "rseq"),
    ("KCMP", "kcmp"),
    ("CACHESTAT_SYSCALL", "cachestat"),
    ("SYSVIPC", "shmget shmat shmctl shmdt semget semop semctl semtimedop msgget msgsnd msgrcv msgctl"),
    ("POSIX_MQUEUE", "mq_open mq_unlink mq_timedsend mq_timedreceive mq_notify mq_getsetattr"),
    ("CROSS_MEMORY_ATTACH", "process_vm_readv process_vm_writev"),
    ("FHANDLE", "name_to_handle_at open_by_handle_at"),
    ("INOTIFY_USER", "inotify_init inotify_init1 inotify_add_watch inotify_rm_watch"),
    ("FANOTIFY", "fanotify_init fanotify_mark"),
    ("BPF_SYSCALL", "bpf"),
    ("PERF_EVENTS", "perf_event_open"),
    ("SECRETMEM", "memfd_secret"),
    ("USERFAULTFD", "userfaultfd"),
    ("KEYS", "add_key request_key keyctl"),
    ("SECURITY_LANDLOCK", "landlock_create_ruleset landlock_add_rule landlock_restrict_self"),
    ("SYSFS_SYSCALL", "sysfs"),
    ("MODIFY_LDT_SYSCALL", "modify_ldt"),
    ("X86_IOPL_IOPERM", "iopl ioperm"),
];

/// One Kconfig setting and the fact that requires it.
pub struct ConfigOption {
    pub option: String,
    pub value: String,
    pub why: String,
}

/// A prefix length as a dotted IPv4 netmask.
pub fn netmask(prefix: u32) -> String {
    let bits = (0xFFFF_FFFFu64 << (32 - prefix.min(32))) & 0xFFFF_FFFF;
    [24, 16, 8, 0].map(|shift| ((bits >> shift) & 0xFF).to_string()).join(".")
}

/// Kconfig fragment: the options, each with the fact that requires it.
pub fn kernel_config(
    facts: &Json,
    services: &[Service],
    syscalls: Option<&Json>,
    bitcode_programs: usize,
) -> Result<Vec<ConfigOption>, String> {
    let net = facts.at("network")?;
    let iface = net.at("interface")?;
    let host = py::to_str(facts.at("hostName")?);
    let prefix = u32::try_from(py::to_int(iface.at("prefixLength")?)?)
        .ok()
        .filter(|prefix| *prefix <= 32)
        .ok_or("network.interface.prefixLength is not between 0 and 32")?;
    let mut params = vec!["console=ttyS0".to_string()];
    params.extend(facts.get("kernelParams").map(Json::items).unwrap_or_default().iter().map(py::to_str));
    // With a block layer the kernel looks for a root device to mount unless
    // the initramfs holds the program rdinit= names. PID 1 is in the kernel
    // here and there is no such program, so name a path that is always there.
    if facts.get("volumes").map(Json::items).is_some_and(|v| !v.is_empty()) {
        params.push("rdinit=/".to_string());
    }
    // Firecracker ends the machine when the guest resets it through the
    // keyboard controller, which is how a stopped image says it is done.
    if py::to_str(facts.at("platform")?) == "firecracker-x86_64" {
        params.push("reboot=k".to_string());
        // The controller has no mouse port and need not be probed:
        // Firecracker's own recommended parameters.
        for param in ["i8042.noaux", "i8042.nomux", "i8042.dumbkbd"] {
            params.push(param.to_string());
        }
    }
    let cmdline = format!(
        "{} ip={}::{}:{}::{}:off",
        params.join(" "),
        py::to_str(iface.at("address")?),
        py::to_str(net.at("defaultGateway")?),
        netmask(prefix),
        py::to_str(iface.at("name")?),
    );

    let mut opts = Vec::new();
    let mut need = |option: &str, value: &str, why: &str| {
        opts.push(ConfigOption { option: option.into(), value: value.into(), why: why.into() });
    };

    let platform = format!("platform {}", py::to_str(facts.at("platform")?));
    let platform = platform.as_str();
    need("64BIT", "y", platform);
    need("EXPERT", "y", "allow turning off features the closure does not use");
    let cpus = facts.get("cpus").map(py::to_int).transpose()?.unwrap_or(1);
    if cpus > 1 {
        let why = format!("nixamura.cpus = {cpus}");
        need("SMP", "y", &why);
        need("NR_CPUS", &cpus.to_string(), &why);
        need("X86_MPPARSE", "y", &format!("{platform}: the firmware's table of processors"));
    }
    need("LTO_CLANG_FULL", "y", "one link-time-optimized image");
    // allnoconfig turns every CPU vulnerability mitigation off; a specialized
    // image must not be weaker than a distribution kernel, so turn the
    // kernel's default-on set back on.
    let ring0 = facts.get("ring0").map(py::truthy).unwrap_or(false);
    if ring0 {
        // One trust domain: the mitigations guard a boundary that is gone.
        need("NIXAMURA_RING0", "y", "nixamura.ring0: services run in ring 0");
        if bitcode_programs > 0 {
            need("NIXAMURA_BUILTIN", "y", "the closure has programs in bitcode form: they are linked into the image");
        }
    } else {
        if bitcode_programs > 0 {
            return Err(format!(
                "the closure has {bitcode_programs} program(s) in bitcode form, which are linked into the kernel image \
                 and run in ring 0; that needs nixamura.ring0 = true"
            ));
        }
        need("CPU_MITIGATIONS", "y", "CPU vulnerability mitigations, as in a distribution kernel");
        for name in py::split(X86_MITIGATIONS) {
            need(&format!("MITIGATION_{name}"), "y", "CPU vulnerability mitigations, as in a distribution kernel");
        }
    }
    need("PRINTK", "y", "service output goes to the console");
    need("BUG", "y", "diagnosable failures");
    need("KALLSYMS", "y", "diagnosable failures");
    need("TTY", "y", &format!("{platform}: serial console"));
    need("SERIAL_8250", "y", &format!("{platform}: serial console"));
    need("SERIAL_8250_CONSOLE", "y", &format!("{platform}: serial console"));
    need("VIRTIO_MENU", "y", platform);
    match py::to_str(facts.at("platform")?).as_str() {
        "qemu-x86_64" => {
            need("PCI", "y", &format!("{platform}: virtio over PCI"));
            need("VIRTIO_PCI", "y", &format!("{platform}: virtio over PCI"));
        }
        "firecracker-x86_64" => {
            // Firecracker's devices are virtio over MMIO. It describes them
            // in ACPI tables, and in its older way of booting as
            // `virtio_mmio.device=` parameters with the processors in an
            // MP table; the image takes either.
            need("VIRTIO_MMIO", "y", &format!("{platform}: virtio over MMIO"));
            need("ACPI", "y", &format!("{platform}: devices are described in ACPI tables"));
            need("PCI", "y", &format!("{platform}: ACPI does not initialize without it"));
            // Without a legacy interrupt controller the serial port's
            // interrupt is only what the ACPI tables say it is; without
            // this, what services write to the console is never sent.
            need("SERIAL_8250_PNP", "y", &format!("{platform}: the serial port's interrupt comes from the ACPI tables"));
            need("VIRTIO_MMIO_CMDLINE_DEVICES", "y", &format!("{platform}: devices named on the command line"));
            need("X86_MPPARSE", "y", &format!("{platform}: the firmware's table of processors"));
            need("HYPERVISOR_GUEST", "y", &format!("{platform}: the KVM clock"));
            need("PARAVIRT", "y", &format!("{platform}: the KVM clock"));
            need("KVM_GUEST", "y", &format!("{platform}: the KVM clock"));
            // The host asks the guest to stop by a Ctrl-Alt-Del on the
            // keyboard controller.
            need("INPUT", "y", &format!("{platform}: the host's request to stop"));
            need("INPUT_KEYBOARD", "y", &format!("{platform}: the host's request to stop"));
            need("SERIO", "y", &format!("{platform}: the host's request to stop"));
            need("SERIO_I8042", "y", &format!("{platform}: the host's request to stop"));
            need("KEYBOARD_ATKBD", "y", &format!("{platform}: the host's request to stop"));
            // The keyboard's Ctrl-Alt-Del is acted on by the virtual
            // terminal's key handling.
            need("VT", "y", &format!("{platform}: the host's request to stop"));
        }
        other => return Err(format!("platform {other} has no device set")),
    }
    need("NETDEVICES", "y", &format!("{platform}: virtio-net"));
    need("NET_CORE", "y", &format!("{platform}: virtio-net"));
    need("VIRTIO_NET", "y", &format!("{platform}: virtio-net"));
    need("HIGH_RES_TIMERS", "y", platform);

    need("BLK_DEV_INITRD", "y", "the closure is linked into the image");
    // The image build compresses the archive itself and hands kbuild the
    // result, which kbuild then embeds as it is.
    need(
        "INITRAMFS_SOURCE",
        "\"nixamura.cpio.zst\"",
        "the closure's files, packed from initramfs.list and compressed",
    );
    need("RD_ZSTD", "y", "the embedded root filesystem is zstd-compressed");
    need("INITRAMFS_COMPRESSION_NONE", "y", "the archive arrives compressed; it is not compressed twice");
    need(
        "SECTION_MISMATCH_WARN_ONLY",
        "y",
        "whole-kernel constant propagation moves boot-time constants into \
         functions only boot code calls; the build check for that is a warning",
    );
    need("NIXAMURA", "y", "the residual init replaces a userspace init");
    need("DEFAULT_HOSTNAME", &format!("\"{host}\""), "networking.hostName");
    need("CMDLINE_BOOL", "y", "boot parameters are static facts");
    need(
        "CMDLINE",
        &format!("\"{cmdline}\""),
        "boot.kernelParams, networking.interfaces, networking.defaultGateway",
    );

    need("BINFMT_ELF", "y", "service executables are ELF");
    need("BINFMT_SCRIPT", "y", "service programs may be #! scripts");
    let users: BTreeSet<&str> = services.iter().map(|s| s.user.name.as_str()).collect();
    let users: Vec<&str> = users.into_iter().collect();
    need("MULTIUSER", "y", &format!("services run as: {}", users.join(", ")));
    need("DEVTMPFS", "y", "residual init mounts /dev");
    need("PROC_FS", "y", "residual init mounts /proc");
    need("PROC_SYSCTL", "y", "residual init mounts /proc");
    need("SYSFS", "y", "residual init mounts /sys");
    need("SHMEM", "y", "root filesystem is tmpfs");
    need("TMPFS", "y", "root filesystem is tmpfs");

    for volume in facts.get("volumes").map(Json::items).unwrap_or_default() {
        let why = format!("fileSystems.\"{}\"", py::to_str(volume.at("mountPoint")?));
        need("BLOCK", "y", &why);
        need("BLK_DEV", "y", &why);
        need("VIRTIO_BLK", "y", &why);
        need("EXT4_FS", "y", &why);
    }

    need("NET", "y", "networking.interfaces");
    need("INET", "y", "networking.interfaces: IPv4 address");
    need("IP_PNP", "y", "static address configured from the command line");
    if net.get("ipv6").is_some_and(py::truthy) {
        need("IPV6", "y", "networking.enableIPv6");
    }

    if facts.get("firewall").is_some_and(|fw| *fw != Json::Null) {
        let why = "networking.firewall: the compiled input rules accept established connections";
        need("NETFILTER", "y", why);
        need("NETFILTER_ADVANCED", "y", why);
        need("NF_CONNTRACK", "y", why);
    }

    let surface = "reached through arguments of calls the closure makes; not yet decided per closure";
    for option in py::split(SYSCALL_SURFACE) {
        // An IPC namespace has nothing in it unless one of the two IPC
        // families is built, and Kconfig will not select it without them.
        if option != "IPC_NS" && !(ring0 && option == "X86_VSYSCALL_EMULATION") {
            need(option, "y", surface);
        }
    }
    // Without an analysis, or with one that could not bound the calls, every
    // system call stays and so does every feature behind one.
    let reachable: Option<BTreeSet<&str>> = match syscalls {
        Some(syscalls) if !py::truthy(syscalls.at("open")?) => {
            Some(syscalls.at("names")?.items().iter().filter_map(Json::as_str).collect())
        }
        _ => None,
    };
    let mut ipc = false;
    for (option, calls) in SYSCALL_GATES {
        let Some(reachable) = &reachable else {
            need(option, "y", "every system call is kept");
            ipc = true;
            continue;
        };
        let gated: BTreeSet<&str> = py::split(calls).collect();
        let used: Vec<&str> = reachable.intersection(&gated).copied().collect();
        if !used.is_empty() {
            need(option, "y", &format!("the closure's programs can call {}", used.join(", ")));
            ipc |= option == "SYSVIPC" || option == "POSIX_MQUEUE";
        }
    }
    if ipc {
        need("IPC_NS", "y", surface);
    }
    Ok(opts)
}

pub fn emit_kernel_config(opts: &[ConfigOption]) -> String {
    let mut lines = vec!["# GENERATED by nixamura. Applied on top of allnoconfig.".to_string(), String::new()];
    for opt in opts {
        lines.push(format!("# {}", opt.why));
        lines.push(format!("CONFIG_{}={}", opt.option, opt.value));
    }
    lines.join("\n") + "\n"
}
