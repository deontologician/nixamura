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

SCHEMA = "nixamura.closure/v1"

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

# <Kind>Directory= settings and where systemd puts them.
DIRECTORY_KINDS = {
    "RuntimeDirectory": ("/run", "RUNTIME_DIRECTORY"),
    "StateDirectory": ("/var/lib", "STATE_DIRECTORY"),
    "CacheDirectory": ("/var/cache", "CACHE_DIRECTORY"),
    "LogsDirectory": ("/var/log", "LOGS_DIRECTORY"),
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
        self.user = fact["user"]
        sc = dict(fact["serviceConfig"])
        where = f"service {self.name}"

        kind = sc.pop("Type", "simple")
        if kind not in ("simple", "exec"):
            raise GenError(f"{where}: Type={kind} is not supported")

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
        if self.restart == "on-failure":
            # The supervisor does not see exit statuses yet.
            raise GenError(f"{where}: Restart=on-failure is not supported yet")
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

        self.dirs = []  # (path, mode)
        self.env = dict(fact.get("environment", {}))
        if self.user["name"] != "root" or "User" in fact["serviceConfig"]:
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
        w(f"static int {svc.ident}_start(void *restart_delay_ms)")
        w("{")
        w("\tnxm_delay((unsigned long)restart_delay_ms);")
        w("\tnxm_setsid();")
        ambient = c_caps(svc.ambient, "0")
        bounding = c_caps(svc.bounding, "CAP_VALID_MASK")
        w(f"\tif (nxm_become({svc.uid}, {svc.gid},")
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
    w("\t\tpid_t dead = nxm_reap();")
    w("")
    first = True
    for svc in services:
        w(f"\t\t{'' if first else '} else '}if (dead == {svc.ident}) {{")
        first = False
        if svc.restart == "always":
            w(f"\t\t\tpr_warn(\"nixamura: {svc.name} exited, restarting in {svc.restart_ms} ms\\n\");")
            w(
                f"\t\t\t{svc.ident} = nxm_spawn({c_string(svc.name)}, "
                f"{svc.ident}_start, {svc.restart_ms});"
            )
        else:
            w(f"\t\t\tpr_warn(\"nixamura: {svc.name} exited\\n\");")
            w(f"\t\t\t{svc.ident} = -1;")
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
        "console=ttyS0 "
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
    need("CMDLINE", f'"{cmdline}"', "networking.interfaces, networking.defaultGateway")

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

    # Socket families and system call groups the binaries use. Curated for
    # now; the call-site extractor will derive this list from the closure.
    curated = "curated; to be derived by the call-site extractor"
    need("UNIX", "y", curated)
    need("FUTEX", "y", curated)
    need("EPOLL", "y", curated)
    need("EVENTFD", "y", curated)
    need("SIGNALFD", "y", curated)
    need("TIMERFD", "y", curated)
    need("AIO", "y", curated)
    need("POSIX_TIMERS", "y", curated)
    need("FILE_LOCKING", "y", curated)
    need("ADVISE_SYSCALLS", "y", curated)
    need("MEMBARRIER", "y", curated)
    need("RSEQ", "y", curated)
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
    class "asserted": true of this appliance by declaration, neither derived
                      nor guarded. These break the project's soundness rule
                      and are listed so each can be derived, guarded or
                      carried in a later version.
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
        "kernel/syscall-groups",
        "asserted",
        "The optional system call groups enabled in kernel.config cover what "
        "the closure's binaries call.",
        "curated list in the generator",
        "none yet; the call-site extractor will derive this",
    )

    not_carried = facts["notCarried"]
    for svc in services:
        dropped = not_carried["services"].get(svc.name, {})
        if dropped.get("sandboxing"):
            add(
                f"service/{svc.name}/sandboxing",
                "asserted",
                f"{svc.name} behaves the same without its systemd sandboxing: "
                + ", ".join(sorted(dropped["sandboxing"]))
                + ".",
                f"systemd.services.{svc.name}.serviceConfig",
                "none: the settings are not enforced",
            )
        if dropped.get("environment"):
            add(
                f"service/{svc.name}/default-environment",
                "asserted",
                f"{svc.name} does not use the environment NixOS adds to every unit: "
                + ", ".join(sorted(dropped["environment"]))
                + ".",
                "NixOS systemd module defaults",
                "exec of a missing program fails with ENOENT",
            )
        if dropped.get("lifecycle"):
            add(
                f"service/{svc.name}/lifecycle",
                "asserted",
                f"{svc.name} is never reloaded: " + ", ".join(sorted(dropped["lifecycle"])) + " dropped.",
                f"systemd.services.{svc.name}.serviceConfig",
                "none needed: configuration cannot change after the build",
            )
        if dropped.get("startLimit"):
            add(
                f"service/{svc.name}/start-limit",
                "asserted",
                f"{svc.name} is restarted without a start rate limit.",
                f"systemd.services.{svc.name}.unitConfig",
                "none",
            )
    add(
        "units-not-carried",
        "asserted",
        "The appliance services do not depend on any other unit of the NixOS "
        "system: " + ", ".join(not_carried["units"]) + ".",
        "evaluated systemd.services",
        "none",
    )
    firewall = not_carried["firewall"]
    if firewall["enable"]:
        add(
            "firewall",
            "asserted",
            "The NixOS firewall is not carried. Only the appliance's own sockets "
            "listen, so open ports are the same, but a closed port answers with a "
            "reset instead of dropping the packet.",
            "networking.firewall",
            "none yet; planned: compile the ruleset into the image",
        )
    add(
        "name-service",
        "asserted",
        "Users, groups and host names resolve from the generated /etc files only; "
        "there is no DNS resolver and no name service daemon.",
        "generator",
        "none",
    )
    add(
        "locale-and-time-zone",
        "asserted",
        "Services run in the C locale and UTC; no locale archive or tzdata is in the image.",
        "generator",
        "none",
    )
    add(
        "logging",
        "asserted",
        "Service stdout and stderr go to the kernel console, not to journald.",
        "generator",
        "none",
    )

    return {
        "schema": "nixamura.manifest/v1",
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
