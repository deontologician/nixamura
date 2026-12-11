"""Unit tests for the generator's parsing of unit settings.

Usage: test_gen.py <path to nixamura_gen.py>
"""
import importlib.util
import sys

spec = importlib.util.spec_from_file_location("nixamura_gen", sys.argv[1])
gen = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gen)


def refuses(fn, *args):
    try:
        fn(*args)
    except gen.GenError:
        return True
    return False


def service(**service_config):
    return {
        "name": "svc",
        "uid": 7,
        "gid": 7,
        "explicitUser": True,
        "user": {"name": "svc", "group": "svc", "home": "/var/empty", "shell": "/bin/nologin"},
        "serviceConfig": {"ExecStart": "/bin/svc", "User": "svc", **service_config},
    }


# Exec lines: the plain subset parses, everything systemd would expand is refused.
assert gen.parse_command("/bin/a -c '/x y' \"z\" ''", "t") == ["/bin/a", "-c", "/x y", "z", ""]
for bad in ["-/bin/a", "@/bin/a b", "/bin/a $MAINPID", "/bin/a %t/x", "/bin/a ; /bin/b",
            "relative arg", "/bin/a 'open", "/bin/a \\n"]:
    assert refuses(gen.parse_command, bad, "t"), bad

assert gen.parse_duration_ms("10s", "t") == 10000
assert gen.parse_duration_ms("500ms", "t") == 500
assert gen.parse_duration_ms(2, "t") == 2000
assert gen.parse_duration_ms("1min", "t") == 60000
assert refuses(gen.parse_duration_ms, "soon", "t")

assert gen.parse_mode("0750", "t") == 0o750
assert refuses(gen.parse_mode, "rwx", "t")
assert gen.parse_caps(["CAP_NET_BIND_SERVICE CAP_SYS_RESOURCE"], "t") == [
    "CAP_NET_BIND_SERVICE", "CAP_SYS_RESOURCE"]
assert refuses(gen.parse_caps, ["~CAP_SYS_ADMIN"], "t")
assert gen.netmask(24) == "255.255.255.0" and gen.netmask(20) == "255.255.240.0"
assert gen.c_string('a"b\\c\n') == '"a\\"b\\\\c\\012"'

# Unit settings resolve to values; anything not understood is an error.
svc = gen.Service(service(RuntimeDirectory="svc", RuntimeDirectoryMode="0700", UMask="0027",
                          Restart="always", RestartSec="2s"))
assert svc.dirs == [("/run/svc", 0o700)]
assert svc.env["RUNTIME_DIRECTORY"] == "/run/svc" and svc.env["USER"] == "svc"
assert (svc.umask, svc.restart, svc.restart_ms) == (0o027, "always", 2000)
assert gen.Service(service()).restart_ms == gen.DEFAULT_RESTART_MS
assert refuses(gen.Service, service(DynamicUser=True))
assert refuses(gen.Service, service(Type="forking"))
assert refuses(gen.Service, service(Restart="on-abort"))
lim = gen.Service(service(Restart="on-failure", LimitNOFILE=4096, SuccessExitStatus="2 SIGUSR1",
                          WorkingDirectory="/srv"))
assert lim.restart == "on-failure" and lim.cwd == "/srv"
assert lim.success == ["nxm_exited(status, 2)", "nxm_signaled(status, SIGUSR1)"]
assert refuses(gen.Service, service(SuccessExitStatus="TEMPFAIL"))
assert refuses(gen.Service, service(RuntimeDirectory="a/b"))
assert refuses(gen.Service, service(ExecStart=["/bin/a", "/bin/b"]))

# Start order follows After=; a cycle is an error.
a, b, c = (gen.Service(dict(service(), name=n)) for n in "abc")
a.after, b.after = ["c"], ["a"]
assert [s.name for s in gen.order_services([a, b, c])] == ["c", "a", "b"]
c.after = ["b"]
assert refuses(gen.order_services, [a, b, c])

# The generated C starts each service once (none of these restart) and keeps
# octal modes octal.
c.after = []
text = gen.emit_closure_c({"hostName": "h", "platform": "p"}, gen.order_services([a, b, c]))
assert text.count("nxm_spawn(") == 3 and "c = -1;" in text and "nxm_umask(0022);" in text

print("PASS: generator unit tests")
