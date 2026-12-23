// SPDX-License-Identifier: GPL-2.0
//! Unit tests for the generator's parsing of unit settings.

use std::collections::BTreeMap;

use super::closure_c::emit_closure_c;
use super::json::{self, Json};
use super::kconfig::netmask;
use super::py;
use super::unit::*;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn list(items: &[&str]) -> Json {
    Json::Array(items.iter().map(|item| Json::str(*item)).collect())
}

/// The facts of a service named svc, with these settings added to its unit.
fn fact(service_config: &[(&str, Json)]) -> Json {
    let mut config = Json::object([("ExecStart", Json::str("/bin/svc")), ("User", Json::str("svc"))]);
    for (key, value) in service_config {
        config.set(*key, value.clone());
    }
    Json::object([
        ("name", Json::str("svc")),
        ("uid", Json::Int(7)),
        ("gid", Json::Int(7)),
        ("explicitUser", Json::Bool(true)),
        (
            "user",
            Json::object([
                ("name", Json::str("svc")),
                ("group", Json::str("svc")),
                ("home", Json::str("/var/empty")),
                ("shell", Json::str("/bin/nologin")),
            ]),
        ),
        ("serviceConfig", config),
    ])
}

fn service(service_config: &[(&str, Json)]) -> Result<Service, String> {
    Service::new(&fact(service_config), "localhost")
}

fn s(text: &str) -> Json {
    Json::str(text)
}

/// Exec lines: the plain subset parses, everything systemd would expand is refused.
#[test]
fn exec_lines_parse() {
    let none = BTreeMap::new();
    assert_eq!(
        parse_command("/bin/a -c '/x y' \"z\" ''", "t", &none, None),
        Ok((strings(&["/bin/a", "-c", "/x y", "z", ""]), vec![]))
    );
    let env = BTreeMap::from([("OPTS".to_string(), "-a  -b".to_string()), ("DIR".to_string(), "/srv".to_string())]);
    let spec = Specifiers::from([('%', "%".to_string()), ('t', "/run".to_string()), ('N', "svc".to_string())]);
    assert_eq!(
        parse_command("-+/bin/a $OPTS ${DIR}/x %t/%N 100%% '$OPTS' a$b", "t", &env, Some(&spec)),
        Ok((
            strings(&["/bin/a", "-a", "-b", "/srv/x", "/run/svc", "100%", "$OPTS", "a$b"]),
            vec!["NXM_IGNORE_FAILURE", "NXM_PRIVILEGED"],
        ))
    );
    assert_eq!(exec_lines(Some(list(&["/bin/a", "", "/bin/b"]))), strings(&["/bin/b"]));
    for bad in [
        ":/bin/a b",
        "/bin/a $MAINPID",
        "/bin/a ${UNSET}",
        "/bin/a %q/x",
        "/bin/a ; /bin/b",
        "relative arg",
        "/bin/a 'open",
        "/bin/a \\q",
    ] {
        assert!(parse_command(bad, "t", &none, None).is_err(), "{bad}");
    }
}

#[test]
fn exec_line_errors_say_what_is_wrong() {
    let none = BTreeMap::new();
    let error = |line| parse_command(line, "t", &none, None).unwrap_err();
    assert_eq!(error(":/bin/a b"), "t: executable prefix ':' is not supported");
    assert_eq!(parse_command("@/bin/a b c", "t", &none, None).unwrap(), (vec!["/bin/a".to_string(), "b".into(), "c".into()], vec!["NXM_ARGV0"]));
    assert_eq!(error("/bin/a $MAINPID"), "t: $MAINPID is not set by the unit, so its value is not static");
    assert_eq!(error("/bin/a %q/x"), "t: specifier %q is not supported");
    assert_eq!(error("/bin/a ; /bin/b"), "t: ';' command separators are not supported");
    assert_eq!(error("relative arg"), "t: command must start with an absolute path");
    assert_eq!(error("/bin/a 'open"), "t: unterminated quote");
    assert_eq!(error("/bin/a \\q"), "t: escape \\q is not supported");
}

#[test]
fn values_parse() {
    assert_eq!(parse_duration_ms(&s("10s"), "t"), Ok(10000));
    assert_eq!(parse_duration_ms(&s("500ms"), "t"), Ok(500));
    assert_eq!(parse_duration_ms(&Json::Int(2), "t"), Ok(2000));
    assert_eq!(parse_duration_ms(&s("1min"), "t"), Ok(60000));
    assert_eq!(parse_duration_ms(&s("soon"), "t"), Err("t: cannot parse time span 'soon'".to_string()));

    assert_eq!(parse_mode(&s("0750"), "t"), Ok(0o750));
    assert!(parse_mode(&s("rwx"), "t").is_err());
    assert_eq!(
        parse_caps(Some(list(&["CAP_NET_BIND_SERVICE CAP_SYS_RESOURCE"])), "t"),
        Ok(strings(&["CAP_NET_BIND_SERVICE", "CAP_SYS_RESOURCE"]))
    );
    assert!(parse_caps(Some(list(&["~CAP_SYS_ADMIN"])), "t").is_err());
    assert_eq!(netmask(24), "255.255.255.0");
    assert_eq!(netmask(20), "255.255.240.0");
    assert_eq!(c_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\012\"");
}

/// Unit settings resolve to values; anything not understood is an error.
#[test]
fn unit_settings_resolve() {
    let svc = service(&[
        ("RuntimeDirectory", s("svc")),
        ("RuntimeDirectoryMode", s("0700")),
        ("UMask", s("0027")),
        ("Restart", s("always")),
        ("RestartSec", s("2s")),
    ])
    .unwrap();
    assert_eq!(svc.dirs, [("/run/svc".to_string(), Some(0o700))]);
    assert_eq!(svc.env["RUNTIME_DIRECTORY"], "/run/svc");
    assert_eq!(svc.env["USER"], "svc");
    assert_eq!((svc.umask, svc.restart.as_str(), svc.restart_ms), (0o027, "always", 2000));
    assert_eq!(service(&[]).unwrap().restart_ms, DEFAULT_RESTART_MS);
    assert!(service(&[("DynamicUser", Json::Bool(true))]).is_err());
    assert!(service(&[("Type", s("socket"))]).is_err());
    assert!(service(&[("Type", s("forking")), ("Restart", s("always"))]).unwrap().forking);
    assert!(service(&[("Restart", s("on-watchdog"))]).is_err());
    let lim = service(&[
        ("Restart", s("on-failure")),
        ("LimitNOFILE", Json::Int(4096)),
        ("SuccessExitStatus", s("2 SIGUSR1")),
        ("WorkingDirectory", s("/srv")),
    ])
    .unwrap();
    assert_eq!(lim.restart, "on-failure");
    assert_eq!(lim.cwd.as_deref(), Some("/srv"));
    assert_eq!(lim.success, ["nxm_exited(status, 2)", "nxm_signaled(status, SIGUSR1)"]);
    assert!(service(&[("SuccessExitStatus", s("TEMPFAIL"))]).is_err());
    assert!(service(&[("RuntimeDirectory", s("a/../b"))]).is_err());
    assert_eq!(
        service(&[("RuntimeDirectory", s("a/b"))]).unwrap().dirs,
        [("/run/a".to_string(), None), ("/run/a/b".to_string(), Some(0o755))]
    );
    assert!(service(&[("ExecStart", list(&["/bin/a", "/bin/b"]))]).is_err());
    let one = service(&[("Type", s("oneshot")), ("ExecStart", list(&["/bin/a", "-/bin/b"]))]).unwrap();
    let argvs: Vec<&Vec<String>> = one.start.iter().map(|command| &command.argv).collect();
    assert_eq!(argvs, [&strings(&["/bin/a"]), &strings(&["/bin/b"])]);
    let note = service(&[("Type", s("notify"))]).unwrap();
    assert_eq!(note.env["NOTIFY_SOCKET"], "/run/nixamura/svc");
}

#[test]
fn unit_errors_say_what_is_wrong() {
    let error = |settings: &[(&str, Json)]| service(settings).unwrap_err();
    assert_eq!(error(&[("DynamicUser", Json::Bool(true))]), "service svc: settings not understood: DynamicUser");
    assert_eq!(error(&[("Type", s("socket"))]), "service svc: Type=socket is not supported");
    assert_eq!(error(&[("Restart", s("on-watchdog"))]), "service svc: Restart=on-watchdog is not supported");
    assert_eq!(error(&[("SuccessExitStatus", s("TEMPFAIL"))]), "service svc: cannot parse exit status 'TEMPFAIL'");
    assert_eq!(error(&[("RuntimeDirectory", s("a/../b"))]), "service svc: RuntimeDirectory=a/../b is not supported");
    assert_eq!(
        error(&[("ExecStart", list(&["/bin/a", "/bin/b"]))]),
        "service svc: exactly one ExecStart is required for Type=simple"
    );
}

fn named(name: &str, after: &[&str]) -> Service {
    let mut fact = fact(&[]);
    fact.set("name", Json::str(name));
    let mut svc = Service::new(&fact, "localhost").unwrap();
    svc.after = strings(after);
    svc
}

/// Start order follows After=; a cycle is an error.
#[test]
fn start_order() {
    let order = order_services(vec![named("a", &["c"]), named("b", &["a"]), named("c", &[])]).unwrap();
    let names: Vec<&str> = order.iter().map(|svc| svc.name.as_str()).collect();
    assert_eq!(names, ["c", "a", "b"]);
    let cycle = order_services(vec![named("a", &["c"]), named("b", &["a"]), named("c", &["b"])]);
    assert_eq!(cycle.unwrap_err(), "ordering cycle through a");
}

/// The generated C starts each service once (none of these restart) and keeps
/// octal modes octal.
#[test]
fn generated_c() {
    let facts = Json::object([("hostName", s("h")), ("platform", s("p"))]);
    let order = order_services(vec![named("a", &["c"]), named("b", &["a"]), named("c", &[])]).unwrap();
    let text = emit_closure_c(&facts, &order).unwrap();
    assert_eq!(text.matches("nxm_spawn(").count(), 3);
    assert!(text.contains("c_unit.pid = -1;"));
    assert!(text.contains("nxm_umask(0022);"));
    assert!(text.contains("nxm_wait_started(&c_unit)"));
    assert!(!text.contains("nxm_wait_started(&b_unit)"));
}

/// The manifest is compared byte for byte, so the JSON writer has to match
/// Python's json.dumps(indent=2), and the reader has to keep key order.
#[test]
fn json_round_trip() {
    let text = "{\"b\": [1, -2, 1.5, 1e-05, 1e+16, true, null], \"a\": {}, \"c\": [], \
                \"s\": \"\u{e9}\u{1f600}\\\"\\\\\\n\\u0001\u{7f}/\"}";
    let value = json::parse(text).unwrap();
    let keys: Vec<&str> = value.pairs().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["b", "a", "c", "s"]);
    assert_eq!(
        json::dumps(&value),
        "{\n  \"b\": [\n    1,\n    -2,\n    1.5,\n    1e-05,\n    1e+16,\n    true,\n    null\n  ],\n  \"a\": {},\n  \
         \"c\": [],\n  \"s\": \"\\u00e9\\ud83d\\ude00\\\"\\\\\\n\\u0001\\u007f/\"\n}"
    );
    // Escapes read back as the characters they name, surrogate pairs included.
    let escaped = "\"\\u00e9\\ud83d\\ude00\\/\"";
    assert_eq!(json::parse(escaped), Ok(Json::str("\u{e9}\u{1f600}/")));
    assert_eq!(json::parse(r#"{"k": 1, "j": 2, "k": 3}"#).unwrap(), Json::object([("k", Json::Int(3)), ("j", Json::Int(2))]));
    for bad in ["", "{", "[1,]", "{\"a\" 1}", "01", "1.", "\"\t\"", "nul", "1 2"] {
        assert!(json::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn python_text() {
    assert_eq!(py::repr("it's"), "\"it's\"");
    assert_eq!(py::repr("a\"b'\n"), "'a\"b\\'\\n'");
    assert_eq!(py::float_repr(0.1), "0.1");
    assert_eq!(py::float_repr(100.0), "100.0");
    assert_eq!(py::float_repr(1e22), "1e+22");
    assert_eq!(py::float_repr(-1.5e-7), "-1.5e-07");
    assert_eq!(py::float_repr(0.0001), "0.0001");
    assert_eq!(py::float_repr(123456789012345680.0), "1.2345678901234568e+17");
    assert_eq!(py::to_str(&Json::Bool(true)), "True");
    assert_eq!(py::to_str(&list(&["a"])), "['a']");
    assert_eq!(py::splitlines("a\r\nb\rc\n"), ["a", "b", "c"]);
    assert_eq!(py::split(" a\tb\u{1f}c ").collect::<Vec<_>>(), ["a", "b", "c"]);
}

#[test]
fn socket_unit_addresses() {
    use super::unit::Listen;
    let l = Listen::parse(true, "80").unwrap();
    assert_eq!((l.family, l.host.as_deref(), l.port), ("NXM_LISTEN_ANY", None, 80));
    let l = Listen::parse(true, "[::]:4369").unwrap();
    assert_eq!((l.family, l.host.as_deref(), l.port), ("AF_INET6", Some("::"), 4369));
    let l = Listen::parse(false, "127.0.0.1:53").unwrap();
    assert_eq!((l.stream, l.family, l.host.as_deref(), l.port), (false, "AF_INET", Some("127.0.0.1"), 53));
    let l = Listen::parse(true, "/run/x.sock").unwrap();
    assert_eq!((l.family, l.host.as_deref()), ("AF_UNIX", Some("/run/x.sock")));
    assert!(Listen::parse(true, "eth0:80").is_err());
    assert!(Listen::parse(true, "@abstract").is_err());
}
