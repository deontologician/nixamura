#!/usr/bin/env python3
"""nixamura generator: closure facts -> residual source.

Input is the facts file written by the configuration extractor
(nix/facts.nix) plus the list of store paths in the closure. Output is a
directory holding everything the kernel build needs that depends on the
closure:

  closure.c          the residual init: the unit graph compiled to C
  kernel.config      Kconfig fragment derived from the facts
  initramfs.list     every file of the closure, in gen_init_cpio format
  etc/               the few /etc files generated from the facts
  manifest.json      every assumption the image relies on

Nothing here interprets units at run time. The generator plays the part of
the init system once, at build time, and writes down what would have happened.
"""

import argparse
import json
import os
import re
import stat
import sys

SCHEMA = "nixamura.closure/v2"

# include/uapi/linux/capability.h
CAPABILITIES = """
CAP_CHOWN CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH CAP_FOWNER CAP_FSETID CAP_KILL
CAP_SETGID CAP_SETUID CAP_SETPCAP CAP_LINUX_IMMUTABLE CAP_NET_BIND_SERVICE
CAP_NET_BROADCAST CAP_NET_ADMIN CAP_NET_RAW CAP_IPC_LOCK CAP_IPC_OWNER
CAP_SYS_MODULE CAP_SYS_RAWIO CAP_SYS_CHROOT CAP_SYS_PTRACE CAP_SYS_PACCT
CAP_SYS_ADMIN CAP_SYS_BOOT CAP_SYS_NICE CAP_SYS_RESOURCE CAP_SYS_TIME
CAP_SYS_TTY_CONFIG CAP_MKNOD CAP_LEASE CAP_AUDIT_WRITE CAP_AUDIT_CONTROL
CAP_SETFCAP CAP_MAC_OVERRIDE CAP_MAC_ADMIN CAP_SYSLOG CAP_WAKE_ALARM
CAP_BLOCK_SUSPEND CAP_AUDIT_READ CAP_PERFMON CAP_BPF CAP_CHECKPOINT_RESTORE
""".split()

# Mitigations that default to on in arch/x86/Kconfig (Linux 6.18), minus
# VMSCAPE, which only applies to a KVM host.
X86_MITIGATIONS = """
PAGE_TABLE_ISOLATION RETPOLINE RETHUNK UNRET_ENTRY CALL_DEPTH_TRACKING
IBPB_ENTRY IBRS_ENTRY SRSO GDS RFDS SPECTRE_BHI MDS TAA MMIO_STALE_DATA L1TF
RETBLEED SPECTRE_V1 SPECTRE_V2 SRBDS SSB ITS TSA
""".split()

# systemd's default RestartSec.
DEFAULT_RESTART_MS = 100

# include/uapi/asm-generic/resource.h, by systemd's Limit<NAME>= spelling.
RLIMITS = {
    "CPU": 0, "FSIZE": 1, "DATA": 2, "STACK": 3, "CORE": 4, "RSS": 5,
    "NPROC": 6, "NOFILE": 7, "MEMLOCK": 8, "AS": 9, "LOCKS": 10,
    "SIGPENDING": 11, "MSGQUEUE": 12, "NICE": 13, "RTPRIO": 14, "RTTIME": 15,
}

# Signals systemd counts as a clean exit for a service's main process.
CLEAN_SIGNALS = ["SIGHUP", "SIGINT", "SIGTERM", "SIGPIPE"]

# Optional system call families and the Kconfig option behind each. The
# closure's binaries are not analysed yet, so the image offers all of them: a
# program may call anything a general-purpose kernel would accept. Pruning
# this list per closure is the call-site extractor's job.
SYSCALL_SURFACE = """
FUTEX FUTEX_PI EPOLL EVENTFD SIGNALFD TIMERFD AIO IO_URING POSIX_TIMERS
FILE_LOCKING ADVISE_SYSCALLS MEMBARRIER RSEQ KCMP CACHESTAT_SYSCALL
SYSVIPC POSIX_MQUEUE CROSS_MEMORY_ATTACH FHANDLE INOTIFY_USER FANOTIFY
DNOTIFY BPF_SYSCALL SECCOMP PERF_EVENTS SECRETMEM USERFAULTFD KEYS
NAMESPACES UTS_NS IPC_NS USER_NS PID_NS NET_NS TIME_NS
SECURITY SECURITY_LANDLOCK
SYSFS_SYSCALL SGETMASK_SYSCALL MODIFY_LDT_SYSCALL X86_IOPL_IOPERM
X86_VSYSCALL_EMULATION ELF_CORE COREDUMP
UNIX PACKET UNIX98_PTYS TMPFS_XATTR TMPFS_POSIX_ACL
""".split()

# <Kind>Directory= settings and where systemd puts them.
DIRECTORY_KINDS = {
    "RuntimeDirectory": ("/run", "RUNTIME_DIRECTORY"),
    "StateDirectory": ("/var/lib", "STATE_DIRECTORY"),
    "CacheDirectory": ("/var/cache", "CACHE_DIRECTORY"),
    "LogsDirectory": ("/var/log", "LOGS_DIRECTORY"),
    "ConfigurationDirectory": ("/etc", "CONFIGURATION_DIRECTORY"),
}


class GenError(Exception):
    pass


def as_list(value):
    if value is None:
        return []
    return value if isinstance(value, list) else [value]


def parse_command(text, where):
    """Split one systemd Exec* line into argv.

    Only the plain subset is accepted: words, single quotes, double quotes.
    Anything systemd would expand or treat specially at run time is refused,
    because expanding it is exactly the work this generator must do instead.
    """
    if text[:1] in "@-:+!|":
        raise GenError(f"{where}: executable prefix {text[0]!r} is not supported")
    argv, word, quote, have = [], [], None, False
    for ch in text:
        if quote:
            if ch == quote:
                quote = None
            elif ch == "\\":
                raise GenError(f"{where}: backslash escapes are not supported")
            else:
                word.append(ch)
        elif ch in "'\"":
            quote, have = ch, True
        elif ch.isspace():
            if have:
                argv.append("".join(word))
            word, have = [], False
        elif ch in "$%;\\":
            raise GenError(f"{where}: {ch!r} (expansion or separator) is not supported")
        else:
            word.append(ch)
            have = True
    if quote:
        raise GenError(f"{where}: unterminated quote")
    if have:
        argv.append("".join(word))
    if not argv or not argv[0].startswith("/"):
        raise GenError(f"{where}: command must start with an absolute path")
    return argv


def parse_duration_ms(value, where):
    """systemd time span -> milliseconds (plain numbers are seconds)."""
    units = {"": 1000, "s": 1000, "sec": 1000, "ms": 1, "min": 60000, "m": 60000, "h": 3600000}
    match = re.fullmatch(r"\s*(\d+(?:\.\d+)?)\s*([a-z]*)\s*", str(value))
    if not match or match.group(2) not in units:
        raise GenError(f"{where}: cannot parse time span {value!r}")
    return int(float(match.group(1)) * units[match.group(2)])


def parse_mode(value, where):
    if not re.fullmatch(r"[0-7]{3,4}", str(value)):
        raise GenError(f"{where}: cannot parse mode {value!r}")
    return int(str(value), 8)


def parse_caps(value, where):
    names = []
    for item in as_list(value):
        names.extend(str(item).split())
    for name in names:
        if name not in CAPABILITIES:
            raise GenError(f"{where}: unknown or unsupported capability {name!r}")
    return names


def parse_rlimit(value, where):
    """Limit<NAME>= value -> (soft, hard) as C expressions."""

    def one(text):
        text = text.strip()
        if text == "infinity":
            return "RLIM_INFINITY"
        if not re.fullmatch(r"\d+", text):
            raise GenError(f"{where}: cannot parse limit {value!r}")
        return text + "UL"

    parts = str(value).split(":")
    if len(parts) > 2:
        raise GenError(f"{where}: cannot parse limit {value!r}")
    return one(parts[0]), one(parts[-1])


def parse_statuses(value, where):
    """SuccessExitStatus= and friends, as C conditions on the wait status.

    Numeric exit codes and signal names; systemd's symbolic exit names
    (TEMPFAIL and so on) are refused.
    """
    tests = []
    for item in as_list(value):
        for word in str(item).split():
            if re.fullmatch(r"\d+", word) and int(word) <= 255:
                tests.append(f"nxm_exited(status, {int(word)})")
            elif re.fullmatch(r"SIG[A-Z0-9]+", word):
                tests.append(f"nxm_signaled(status, {word})")
            else:
                raise GenError(f"{where}: cannot parse exit status {word!r}")
    return tests


def parse_assignments(items, where):
    """Environment= entries: plain NAME=value words, no quoting."""
    env = {}
    for item in items:
        for word in str(item).split():
            match = re.fullmatch(r"([A-Za-z_][A-Za-z0-9_]*)=([^\s\"'\\$]*)", word)
            if not match:
                raise GenError(f"{where}: cannot parse environment assignment {word!r}")
            env[match.group(1)] = match.group(2)
    return env


def read_environment_file(path, where):
    """EnvironmentFile=: evaluated at build time, so the file must be in the store."""
    if not path.startswith("/nix/store/"):
        raise GenError(f"{where}: EnvironmentFile={path} is not a store path; its contents are not static")
    env = {}
    with open(path) as handle:
        for line in handle:
            line = line.strip()
            if not line or line[0] in "#;":
                continue
            match = re.fullmatch(r"([A-Za-z_][A-Za-z0-9_]*)=([^\s\"'\\]*)", line)
            if not match:
                raise GenError(f"{where}: cannot parse line in {path}: {line!r}")
            env[match.group(1)] = match.group(2)
    return env


def c_string(text):
    out = []
    for byte in text.encode():
        ch = chr(byte)
        if ch in '"\\':
            out.append("\\" + ch)
        elif 32 <= byte < 127:
            out.append(ch)
        else:
            out.append(f"\\{byte:03o}")
    return '"' + "".join(out) + '"'


def c_ident(name):
    return re.sub(r"[^A-Za-z0-9]", "_", name)


def c_caps(names, default):
    if names is None:
        return default
    if not names:
        return "0"
    return " | ".join(f"NXM_CAP({n})" for n in names)


class Service:
    """One appliance service, with every unit setting resolved to a value."""

    def __init__(self, fact):
        self.name = fact["name"]
        self.ident = c_ident(self.name)
        self.description = fact.get("description") or self.name
        self.after = [u.removesuffix(".service") for u in fact.get("after", [])]
        self.uid, self.gid = fact["uid"], fact["gid"]
        self.groups = fact.get("groups", [])
        self.user = fact["user"]
        sc = dict(fact["serviceConfig"])
        where = f"service {self.name}"

        # Type=notify only changes when dependents may start, and the
        # extractor refuses a notify service that has dependents.
        kind = sc.pop("Type", "simple")
        if kind not in ("simple", "exec", "notify"):
            raise GenError(f"{where}: Type={kind} is not supported")
        sc.pop("NotifyAccess", None)

        start = as_list(sc.pop("ExecStart", None))
        if len(start) != 1:
            raise GenError(f"{where}: exactly one ExecStart is required")
        self.argv = parse_command(start[0], f"{where}: ExecStart")
        self.pre = [
            parse_command(cmd, f"{where}: ExecStartPre")
            for cmd in as_list(sc.pop("ExecStartPre", None))
        ]

        sc.pop("User", None)
        sc.pop("Group", None)

        self.restart = sc.pop("Restart", "no")
        if self.restart not in ("no", "always", "on-failure"):
            raise GenError(f"{where}: Restart={self.restart} is not supported")
        self.success = parse_statuses(sc.pop("SuccessExitStatus", []), where)
        self.no_restart = parse_statuses(sc.pop("RestartPreventExitStatus", []), where)
        self.restart_ms = (
            parse_duration_ms(sc.pop("RestartSec"), f"{where}: RestartSec")
            if "RestartSec" in sc
            else DEFAULT_RESTART_MS
        )

        self.umask = parse_mode(sc.pop("UMask", "0022"), f"{where}: UMask")
        self.ambient = parse_caps(sc.pop("AmbientCapabilities", []), where)
        self.bounding = (
            parse_caps(sc.pop("CapabilityBoundingSet"), where)
            if "CapabilityBoundingSet" in sc
            else None
        )
        self.no_new_privs = bool(sc.pop("NoNewPrivileges", False))

        self.cwd = sc.pop("WorkingDirectory", None)
        if self.cwd is not None and not str(self.cwd).startswith("/"):
            raise GenError(f"{where}: WorkingDirectory={self.cwd} must be an absolute path")
        self.rlimits = []
        for key in sorted(k for k in sc if k.startswith("Limit")):
            if key[5:] not in RLIMITS:
                raise GenError(f"{where}: {key} is not a known resource limit")
            self.rlimits.append((key[5:], *parse_rlimit(sc.pop(key), f"{where}: {key}")))

        # Environment, in systemd's order of precedence: EnvironmentFile=
        # overrides Environment=, which overrides the manager's defaults.
        self.dirs = []  # (path, mode)
        self.env = dict(fact.get("environment", {}))
        self.env.update(parse_assignments(as_list(sc.pop("Environment", [])), where))
        for path in as_list(sc.pop("EnvironmentFile", [])):
            self.env.update(read_environment_file(str(path), where))
        if fact.get("explicitUser"):
            # systemd sets these for a service that names a User=.
            self.env.setdefault("USER", self.user["name"])
            self.env.setdefault("LOGNAME", self.user["name"])
            self.env.setdefault("HOME", self.user["home"])
            self.env.setdefault("SHELL", self.user["shell"])
        for key, (base, var) in DIRECTORY_KINDS.items():
            names = str(sc.pop(key, "")).split()
            mode = parse_mode(sc.pop(key + "Mode", "0755"), f"{where}: {key}Mode")
            for name in names:
                if "/" in name or name in (".", ".."):
                    raise GenError(f"{where}: {key}={name}: nested names are not supported")
                self.dirs.append((f"{base}/{name}", mode))
            if names:
                self.env[var] = ":".join(f"{base}/{n}" for n in names)

        if sc:
            raise GenError(f"{where}: settings not understood: {', '.join(sorted(sc))}")


def order_services(services):
    """Topological order by After=. Ties keep the order of the facts file."""
    by_name = {s.name: s for s in services}
    done, order = set(), []

    def visit(svc, trail):
        if svc.name in done:
            return
        if svc.name in trail:
            raise GenError(f"ordering cycle through {svc.name}")
        for dep in svc.after:
            visit(by_name[dep], trail | {svc.name})
        done.add(svc.name)
        order.append(svc)

    for svc in services:
        visit(svc, frozenset())
    return order


# --------------------------------------------------------------------------
# closure.c


def emit_closure_c(facts, services):
    out = []
    w = out.append
    w("// SPDX-License-Identifier: GPL-2.0")
    w("/*")
    w(" * GENERATED by nixamura from a NixOS closure. Do not edit.")
    w(" *")
    w(f" * Host: {facts['hostName']}   Platform: {facts['platform']}")
    w(" * Services, in start order: " + ", ".join(s.name for s in services))
    w(" *")
    w(" * This file is the init system specialized to one unit graph. Ordering,")
    w(" * users, directories and restart policy were resolved at build time; what")
    w(" * is left is the sequence of kernel calls that starts the services.")
    w(" */")
    w('#include "nixamura.h"')
    w("")

    for svc in services:
        env = [f"{k}={v}" for k, v in sorted(svc.env.items())]
        w(f"/* {svc.name}: {svc.description} */")
        w(f"static const char *const {svc.ident}_envp[] = {{")
        for item in env:
            w(f"\t{c_string(item)},")
        w("\tNULL,")
        w("};")
        for i, argv in enumerate(svc.pre):
            w(f"static const char *const {svc.ident}_pre{i}_argv[] = {{")
            for arg in argv:
                w(f"\t{c_string(arg)},")
            w("\tNULL,")
            w("};")
            w(f"static const struct nxm_cmd {svc.ident}_pre{i} = {{")
            w(f"\t.name = {c_string(svc.name)},")
            w(f"\t.argv = {svc.ident}_pre{i}_argv,")
            w(f"\t.envp = {svc.ident}_envp,")
            w("};")
        w(f"static const char *const {svc.ident}_argv[] = {{")
        for arg in svc.argv:
            w(f"\t{c_string(arg)},")
        w("\tNULL,")
        w("};")
        w("")
        if svc.groups:
            gids = ", ".join(str(g) for g in svc.groups)
            w(f"static const gid_t {svc.ident}_groups[] = {{ {gids} }};")
        w(f"static int {svc.ident}_start(void *restart_delay_ms)")
        w("{")
        w("\tnxm_delay((unsigned long)restart_delay_ms);")
        w("\tnxm_setsid();")
        ambient = c_caps(svc.ambient, "0")
        bounding = c_caps(svc.bounding, "CAP_VALID_MASK")
        for name, soft, hard in svc.rlimits:
            w(f"\tnxm_rlimit(RLIMIT_{name}, {soft}, {hard});")
        if svc.cwd:
            w(f"\tif (nxm_chdir({c_string(svc.cwd)}))")
            w("\t\tdo_exit(200 << 8);")
        groups = f"{svc.ident}_groups, {len(svc.groups)}" if svc.groups else "NULL, 0"
        w(f"\tif (nxm_become({svc.uid}, {svc.gid}, {groups},")
        w(f"\t\t       {ambient},")
        w(f"\t\t       {bounding}))")
        w("\t\tdo_exit(126 << 8);")
        w(f"\tnxm_umask({svc.umask:04o});")
        if svc.no_new_privs:
            w("\tnxm_no_new_privs();")
        for i in range(len(svc.pre)):
            w(f"\tif (nxm_run(&{svc.ident}_pre{i}))")
            w("\t\tdo_exit(1 << 8);")
        w(f"\treturn nxm_exec({c_string(svc.name)}, {svc.ident}_argv, {svc.ident}_envp);")
        w("}")
        w("")

    w("/*")
    w(" * Boot-time setup. Runs once, before init memory is freed. The directory")
    w(" * tree, including each service's runtime, log and cache directories, is")
    w(" * already in the image, so only the kernel filesystems are mounted here.")
    w(" */")
    w("static int __init nixamura_setup(void)")
    w("{")
    w("\twait_for_initramfs();")
    w('\tnxm_mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID);')
    w('\tnxm_mount("proc", "/proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC);')
    w('\tnxm_mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NODEV | MS_NOEXEC);')
    w('\tnxm_mkdir("/dev/pts", 0755);')
    w('\tnxm_mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC);')
    w('\tnxm_mkdir("/dev/shm", 01777);')
    w('\tnxm_mount("tmpfs", "/dev/shm", "tmpfs", MS_NOSUID | MS_NODEV);')
    w("\treturn 0;")
    w("}")
    w("late_initcall_sync(nixamura_setup);")
    w("")
    w("/*")
    w(" * PID 1. Starts every service in dependency order, then supervises: when")
    w(" * a child exits, the matching service is started again if its unit said")
    w(" * Restart=always. Orphans are reparented here and reaped by the same loop.")
    w(" */")
    w("int nixamura_main(void)")
    w("{")
    for svc in services:
        w(f"\tpid_t {svc.ident};")
    w("")
    w(f"\tpr_info(\"nixamura: starting {len(services)} services\\n\");")
    for svc in services:
        w(f"\t{svc.ident} = nxm_spawn({c_string(svc.name)}, {svc.ident}_start, 0);")
    w("")
    w("\tfor (;;) {")
    w("\t\tint status;")
    w("\t\tpid_t dead = nxm_reap(&status);")
    w("")
    first = True
    for svc in services:
        w(f"\t\t{'' if first else '} else '}if (dead == {svc.ident}) {{")
        first = False
        codes = " || ".join(["nxm_exited(status, 0)"] + svc.success)
        clean = f"{codes} || nxm_clean_signal(status)"
        prevent = " || ".join(svc.no_restart)
        if svc.restart == "always":
            cond = "true"
        elif svc.restart == "on-failure":
            cond = f"!({clean})"
        else:
            cond = "false"
        if prevent and cond != "false":
            cond = f"({cond}) && !({prevent})"
        spawn = f"{svc.ident} = nxm_spawn({c_string(svc.name)}, {svc.ident}_start, {svc.restart_ms});"
        if cond == "false":
            w(f"\t\t\tpr_warn(\"nixamura: {svc.name} exited (status 0x%x)\\n\", status);")
            w(f"\t\t\t{svc.ident} = -1;")
        elif cond == "true":
            w(f"\t\t\tpr_warn(\"nixamura: {svc.name} exited (status 0x%x), restarting in {svc.restart_ms} ms\\n\", status);")
            w(f"\t\t\t{spawn}")
        else:
            w(f"\t\t\tif ({cond}) {{")
            w(f"\t\t\t\tpr_warn(\"nixamura: {svc.name} exited (status 0x%x), restarting in {svc.restart_ms} ms\\n\", status);")
            w(f"\t\t\t\t{spawn}")
            w("\t\t\t} else {")
            w(f"\t\t\t\tpr_warn(\"nixamura: {svc.name} exited (status 0x%x), not restarting\\n\", status);")
            w(f"\t\t\t\t{svc.ident} = -1;")
            w("\t\t\t}")
    if services:
        w("\t\t}")
    w("\t}")
    w("}")
    return "\n".join(out) + "\n"


# --------------------------------------------------------------------------
# kernel.config


def netmask(prefix):
    bits = (0xFFFFFFFF << (32 - prefix)) & 0xFFFFFFFF
    return ".".join(str((bits >> s) & 0xFF) for s in (24, 16, 8, 0))


def kernel_config(facts, services, outdir):
    """Kconfig fragment: (option, value, the fact that requires it)."""
    net = facts["network"]
    iface = net["interface"]
    script_execs = [
        argv[0] for svc in services for argv in [svc.argv] + svc.pre if is_script(argv[0])
    ]
    cmdline = (
        " ".join(["console=ttyS0"] + facts.get("kernelParams", [])) + " "
        f"ip={iface['address']}::{net['defaultGateway']}:"
        f"{netmask(iface['prefixLength'])}::{iface['name']}:off"
    )

    opts = []

    def need(option, value, why):
        opts.append((option, value, why))

    platform = f"platform {facts['platform']}"
    need("64BIT", "y", platform)
    need("EXPERT", "y", "allow turning off features the closure does not use")
    need("LTO_CLANG_FULL", "y", "one link-time-optimized image")
    # allnoconfig turns every CPU vulnerability mitigation off; a specialized
    # image must not be weaker than a distribution kernel, so turn the
    # kernel's default-on set back on.
    need("CPU_MITIGATIONS", "y", "CPU vulnerability mitigations, as in a distribution kernel")
    for name in X86_MITIGATIONS:
        need(f"MITIGATION_{name}", "y", "CPU vulnerability mitigations, as in a distribution kernel")
    need("PRINTK", "y", "service output goes to the console")
    need("BUG", "y", "diagnosable failures")
    need("KALLSYMS", "y", "diagnosable failures")
    need("TTY", "y", platform + ": serial console")
    need("SERIAL_8250", "y", platform + ": serial console")
    need("SERIAL_8250_CONSOLE", "y", platform + ": serial console")
    need("PCI", "y", platform + ": virtio over PCI")
    need("VIRTIO_MENU", "y", platform)
    need("VIRTIO_PCI", "y", platform + ": virtio over PCI")
    need("NETDEVICES", "y", platform + ": virtio-net")
    need("NET_CORE", "y", platform + ": virtio-net")
    need("VIRTIO_NET", "y", platform + ": virtio-net")
    need("HIGH_RES_TIMERS", "y", platform)

    need("BLK_DEV_INITRD", "y", "the closure is linked into the image")
    need("INITRAMFS_SOURCE", f'"{outdir}/initramfs.list"', "the closure's files")
    need("INITRAMFS_COMPRESSION_NONE", "y", "the image is compressed once, as a whole")
    need("NIXAMURA", "y", "the residual init replaces a userspace init")
    need("DEFAULT_HOSTNAME", f'"{facts["hostName"]}"', "networking.hostName")
    need("CMDLINE_BOOL", "y", "boot parameters are static facts")
    need("CMDLINE", f'"{cmdline}"', "boot.kernelParams, networking.interfaces, networking.defaultGateway")

    need("BINFMT_ELF", "y", "service executables are ELF")
    if script_execs:
        need("BINFMT_SCRIPT", "y", "#! script executed: " + script_execs[0])
    need("MULTIUSER", "y", "services run as: " + ", ".join(sorted({s.user["name"] for s in services})))
    need("DEVTMPFS", "y", "residual init mounts /dev")
    need("PROC_FS", "y", "residual init mounts /proc")
    need("PROC_SYSCTL", "y", "residual init mounts /proc")
    need("SYSFS", "y", "residual init mounts /sys")
    need("SHMEM", "y", "root filesystem is tmpfs")
    need("TMPFS", "y", "root filesystem is tmpfs")

    need("NET", "y", "networking.interfaces")
    need("INET", "y", "networking.interfaces: IPv4 address")
    need("IP_PNP", "y", "static address configured from the command line")
    if net.get("ipv6"):
        need("IPV6", "y", "networking.enableIPv6")

    surface = "general-purpose system call surface; not yet pruned per closure"
    for option in SYSCALL_SURFACE:
        need(option, "y", surface)
    return opts


def is_script(path):
    try:
        with open(path, "rb") as handle:
            return handle.read(2) == b"#!"
    except OSError:
        return False


def emit_kernel_config(opts):
    lines = ["# GENERATED by nixamura. Applied on top of allnoconfig.", ""]
    for option, value, why in opts:
        lines.append(f"# {why}")
        lines.append(f"CONFIG_{option}={value}")
    return "\n".join(lines) + "\n"


# --------------------------------------------------------------------------
# initramfs.list and /etc


def emit_etc(facts, services, outdir):
    users = {"root": (0, 0, "/root", "/bin/sh")}
    groups = {"root": 0}
    for svc in services:
        users[svc.user["name"]] = (svc.uid, svc.gid, svc.user["home"], svc.user["shell"])
        groups[svc.user["group"]] = svc.gid
    files = {
        "passwd": "".join(
            f"{name}:x:{uid}:{gid}::{home}:{shell}\n"
            for name, (uid, gid, home, shell) in sorted(users.items(), key=lambda kv: kv[1][0])
        ),
        "group": "".join(f"{name}:x:{gid}:\n" for name, gid in sorted(groups.items(), key=lambda kv: kv[1])),
        "hosts": f"127.0.0.1 localhost\n::1 localhost\n127.0.0.2 {facts['hostName']}\n",
        # Names resolve from the files above only; there is no resolver.
        "nsswitch.conf": "passwd: files\ngroup: files\nhosts: files\n",
        "hostname": facts["hostName"] + "\n",
    }
    os.makedirs(os.path.join(outdir, "etc"), exist_ok=True)
    for name, content in files.items():
        with open(os.path.join(outdir, "etc", name), "w") as handle:
            handle.write(content)
    return sorted(files)


def emit_initramfs_list(services, store_paths, etc_files, outdir):
    lines = ["# GENERATED by nixamura: the root filesystem, in gen_init_cpio format."]
    stats = {"files": 0, "dirs": 0, "symlinks": 0, "bytes": 0}

    def entry(text, name):
        if re.search(r"\s", name):
            raise GenError(f"file name with whitespace cannot go in the image: {name!r}")
        lines.append(text)

    def add_dir(path, mode, uid=0, gid=0):
        entry(f"dir {path} {mode:o} {uid} {gid}", path)
        stats["dirs"] += 1

    for path, mode in [
        ("/dev", 0o755),
        ("/proc", 0o555),
        ("/sys", 0o555),
        ("/etc", 0o755),
        ("/root", 0o700),
        ("/run", 0o755),
        ("/tmp", 0o1777),
        ("/var", 0o755),
        ("/var/empty", 0o555),
        ("/var/lib", 0o755),
        ("/var/cache", 0o755),
        ("/var/log", 0o755),
        ("/nix", 0o755),
        ("/nix/store", 0o755),
    ]:
        add_dir(path, mode)

    lines.append("# console for PID 1 before devtmpfs is mounted")
    lines.append("nod /dev/console 600 0 0 c 5 1")

    lines.append("# service directories (RuntimeDirectory=, LogsDirectory=, ...)")
    for svc in services:
        for path, mode in svc.dirs:
            add_dir(path, mode, svc.uid, svc.gid)

    lines.append("# generated from the facts")
    for name in etc_files:
        entry(f"file /etc/{name} {outdir}/etc/{name} 644 0 0", name)
        stats["files"] += 1

    for root in sorted(store_paths):
        lines.append(f"# {root}")
        if os.path.islink(root):
            entry(f"slink {root} {os.readlink(root)} 777 0 0", root)
            stats["symlinks"] += 1
            continue
        if not os.path.isdir(root):
            mode = stat.S_IMODE(os.lstat(root).st_mode)
            entry(f"file {root} {root} {mode:o} 0 0", root)
            stats["files"] += 1
            stats["bytes"] += os.path.getsize(root)
            continue
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames.sort()
            add_dir(dirpath, stat.S_IMODE(os.lstat(dirpath).st_mode))
            for name in sorted(filenames) + [d for d in dirnames if os.path.islink(os.path.join(dirpath, d))]:
                path = os.path.join(dirpath, name)
                info = os.lstat(path)
                if stat.S_ISLNK(info.st_mode):
                    entry(f"slink {path} {os.readlink(path)} 777 0 0", path)
                    stats["symlinks"] += 1
                elif stat.S_ISREG(info.st_mode):
                    entry(f"file {path} {path} {stat.S_IMODE(info.st_mode):o} 0 0", path)
                    stats["files"] += 1
                    stats["bytes"] += info.st_size
                else:
                    raise GenError(f"unsupported file type in closure: {path}")
            dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
    return "\n".join(lines) + "\n", stats


# --------------------------------------------------------------------------
# manifest.json


def emit_manifest(facts, services, config_opts, store_paths, stats):
    """Every assumption the image relies on, and how each is secured.

    class "static":   derived from the closure; folded in unconditionally.
    class "acknowledged": neither derived nor guarded; the author listed its
                          id in nixamura.assume. These are the debts against
                          the project's soundness rule.
    """
    assumptions = []

    def add(ident, klass, statement, source, guard):
        assumptions.append(
            {"id": ident, "class": klass, "statement": statement, "source": source, "guard": guard}
        )

    immutable = "none needed: the value lives in the read-only image"
    names = ", ".join(s.name for s in services)
    add(
        "service-set",
        "static",
        f"The system runs exactly these services, started in this order: {names}.",
        "nixamura.services; systemd After= ordering",
        immutable,
    )
    for svc in services:
        add(
            f"service/{svc.name}/exec",
            "static",
            f"{svc.name} runs {' '.join(svc.argv)} as uid {svc.uid}, gid {svc.gid}, "
            f"umask {svc.umask:04o}, restart={svc.restart}.",
            f"systemd.services.{svc.name}.serviceConfig; users.users.{svc.user['name']}",
            immutable,
        )
    net = facts["network"]
    add(
        "network/address",
        "static",
        f"{net['interface']['name']} has {net['interface']['address']}/"
        f"{net['interface']['prefixLength']}, default route via {net['defaultGateway']}.",
        "networking.interfaces; networking.defaultGateway",
        immutable,
    )
    add(
        "kernel/config",
        "static",
        f"The kernel is built from allnoconfig plus {len(config_opts)} options; "
        "each records the fact that requires it (see kernel.config).",
        "generator",
        "a missing feature fails loudly: ENOSYS or a boot failure",
    )
    add(
        "kernel/syscall-surface",
        "static",
        "The kernel offers the general-purpose system call surface; no call is "
        "removed on the strength of the closure yet.",
        "generator",
        "a missing feature fails loudly with ENOSYS",
    )
    # Vouched for by the author in nixamura.assume; the extractor refuses to
    # build while any of these is unacknowledged.
    for item in facts["assumptions"]:
        add(item["id"], "acknowledged", item["statement"], item["source"], item["guard"])

    return {
        "schema": "nixamura.manifest/v2",
        "closure": {
            "hostName": facts["hostName"],
            "platform": facts["platform"],
            "storePaths": sorted(store_paths),
            **stats,
        },
        "kernelConfig": [{"option": f"CONFIG_{o}", "value": v, "reason": why} for o, v, why in config_opts],
        "assumptions": assumptions,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--facts", required=True, help="facts JSON from nix/facts.nix")
    parser.add_argument("--store-paths", required=True, help="file listing the closure's store paths")
    parser.add_argument("--out", required=True, help="output directory (absolute)")
    args = parser.parse_args()

    with open(args.facts) as handle:
        facts = json.load(handle)
    if facts.get("schema") != SCHEMA:
        raise GenError(f"facts schema is {facts.get('schema')!r}, expected {SCHEMA!r}")
    facts_path = os.path.realpath(args.facts)
    with open(args.store_paths) as handle:
        store_paths = [p for p in handle.read().split() if os.path.realpath(p) != facts_path]

    outdir = os.path.abspath(args.out)
    os.makedirs(outdir, exist_ok=True)
    services = order_services([Service(fact) for fact in facts["services"]])

    etc_files = emit_etc(facts, services, outdir)
    initramfs, stats = emit_initramfs_list(services, store_paths, etc_files, outdir)
    config_opts = kernel_config(facts, services, outdir)
    outputs = {
        "closure.c": emit_closure_c(facts, services),
        "kernel.config": emit_kernel_config(config_opts),
        "initramfs.list": initramfs,
        "manifest.json": json.dumps(
            emit_manifest(facts, services, config_opts, store_paths, stats), indent=2
        )
        + "\n",
    }
    for name, content in outputs.items():
        with open(os.path.join(outdir, name), "w") as handle:
            handle.write(content)


if __name__ == "__main__":
    try:
        main()
    except GenError as error:
        sys.exit(f"nixamura-gen: {error}")
