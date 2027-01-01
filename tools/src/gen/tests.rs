// SPDX-License-Identifier: GPL-2.0
//! Unit tests for the generator's parsing of unit settings.

use std::collections::BTreeMap;

use super::closure_c::emit_closure_c;
use super::facts::{Facts, ServiceFact, Setting, Syscalls};
use super::kconfig::{kernel_config, netmask};
use super::manifest::emit_manifest;
use super::rootfs::Stats;
use super::unit::*;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn s(text: &str) -> Setting {
    Setting::Text(text.into())
}

fn list(items: &[&str]) -> Setting {
    Setting::List(items.iter().map(|item| s(item)).collect())
}

/// The facts of a service named svc, with these settings added to its unit.
fn fact(service_config: &[(&str, Setting)]) -> ServiceFact {
    let mut config = BTreeMap::from([("ExecStart".to_string(), s("/bin/svc")), ("User".to_string(), s("svc"))]);
    config.extend(service_config.iter().map(|(key, value)| (key.to_string(), value.clone())));
    ServiceFact {
        name: "svc".into(),
        uid: Some(7),
        gid: Some(7),
        explicit_user: true,
        user: User { name: "svc".into(), group: "svc".into(), home: "/var/empty".into(), shell: "/bin/nologin".into() },
        service_config: config,
        ..Default::default()
    }
}

fn service(service_config: &[(&str, Setting)]) -> Result<Service, String> {
    Service::new(&fact(service_config), "localhost")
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
    assert_eq!(parse_duration_ms("10s", "t"), Ok(10000));
    assert_eq!(parse_duration_ms("500ms", "t"), Ok(500));
    assert_eq!(parse_duration_ms(&Setting::Int(2).to_string(), "t"), Ok(2000));
    assert_eq!(parse_duration_ms(&Setting::Float(1.5).to_string(), "t"), Ok(1500));
    assert_eq!(parse_duration_ms("1min", "t"), Ok(60000));
    assert_eq!(parse_duration_ms("soon", "t"), Err("t: cannot parse time span \"soon\"".to_string()));

    assert_eq!(parse_mode("0750", "t"), Ok(0o750));
    assert_eq!(parse_mode("27", "t"), Ok(0o27));
    assert!(parse_mode("17777", "t").is_err());
    assert!(parse_mode("rwx", "t").is_err());
    assert_eq!(
        parse_caps(&strings(&["CAP_NET_BIND_SERVICE cap_sys_resource"]), "t"),
        Ok(strings(&["CAP_NET_BIND_SERVICE", "CAP_SYS_RESOURCE"]))
    );
    assert!(parse_caps(&strings(&["~CAP_SYS_ADMIN"]), "t").is_err());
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
    assert!(service(&[("DynamicUser", Setting::Flag(true))]).is_err());
    assert!(service(&[("Type", s("socket"))]).is_err());
    assert!(service(&[("Type", s("forking")), ("Restart", s("always"))]).unwrap().forking);
    assert!(service(&[("Restart", s("on-watchdog"))]).is_err());
    let lim = service(&[
        ("Restart", s("on-failure")),
        ("LimitNOFILE", Setting::Int(4096)),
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
    let error = |settings: &[(&str, Setting)]| service(settings).unwrap_err();
    assert_eq!(error(&[("DynamicUser", Setting::Flag(true))]), "service svc: settings not understood: DynamicUser");
    assert_eq!(error(&[("Type", s("socket"))]), "service svc: Type=socket is not supported");
    assert_eq!(error(&[("Restart", s("on-watchdog"))]), "service svc: Restart=on-watchdog is not supported");
    assert_eq!(error(&[("SuccessExitStatus", s("TEMPFAIL"))]), "service svc: cannot parse exit status \"TEMPFAIL\"");
    assert_eq!(error(&[("RuntimeDirectory", s("a/../b"))]), "service svc: RuntimeDirectory=a/../b is not supported");
    assert_eq!(
        error(&[("ExecStart", list(&["/bin/a", "/bin/b"]))]),
        "service svc: exactly one ExecStart is required for Type=simple"
    );
}

fn named(name: &str, after: &[&str]) -> Service {
    let fact = ServiceFact { name: name.into(), ..fact(&[]) };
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
    let facts = Facts { host_name: "h".into(), platform: "p".into(), ..Default::default() };
    let order = order_services(vec![named("a", &["c"]), named("b", &["a"]), named("c", &[])]).unwrap();
    let text = emit_closure_c(&facts, &order);
    assert_eq!(text.matches("nxm_spawn(").count(), 3);
    assert!(text.contains("c_unit.pid = -1;"));
    assert!(text.contains("nxm_umask(0022);"));
    assert!(text.contains("nxm_wait_started(&c_unit)"));
    assert!(!text.contains("nxm_wait_started(&b_unit)"));
}

/// A setting is a scalar or a list, and reads as the unit file would spell it.
#[test]
fn settings_read() {
    let read = |text: &str| serde_json::from_str::<Setting>(text).unwrap();
    assert_eq!(read("\"a\""), s("a"));
    assert_eq!(read("[\"a\", 2, true]").list(), [s("a"), Setting::Int(2), Setting::Flag(true)]);
    assert_eq!(read("7").list(), [Setting::Int(7)]);
    assert!(read("null").list().is_empty());
    assert_eq!(read("[\"a b\", 2, false, 0.5]").to_string(), "a b 2 false 0.5");
    assert!(serde_json::from_str::<Setting>("{}").is_err());
    for (text, flag) in [("true", true), ("\"yes\"", true), ("\"on\"", true), ("1", true), ("false", false), ("\"no\"", false)] {
        assert_eq!(read(text).flag(), Ok(flag), "{text}");
    }
    assert!(read("\"maybe\"").flag().is_err());
    assert!(service(&[("NoNewPrivileges", s("on"))]).unwrap().no_new_privs);
    assert!(!service(&[("NoNewPrivileges", s("false"))]).unwrap().no_new_privs);
    assert_eq!(
        service(&[("NoNewPrivileges", s("maybe"))]).unwrap_err(),
        "service svc: NoNewPrivileges: \"maybe\" is not a boolean"
    );
    assert_eq!(service(&[("Nice", s(" -5 "))]).unwrap().nice, Some(-5));
    assert_eq!(service(&[("Nice", s("low"))]).unwrap_err(), "service svc: Nice: \"low\" is not an integer");
    // No value is the setting left unset, but still a setting that has to be understood.
    assert_eq!(service(&[("WorkingDirectory", Setting::Null)]).unwrap().cwd, None);
    assert!(service(&[("Wibble", Setting::Null)]).is_err());
}

const FACTS: &str = r#"{
  "schema": "nixamura.closure/v2", "system": "x86_64-linux", "platform": "qemu-x86_64", "ring0": true,
  "hostName": "box", "kernelParams": ["quiet"],
  "network": {"interface": {"name": "eth0", "address": "10.0.0.2", "prefixLength": 24}, "defaultGateway": "10.0.0.1"},
  "firewall": null,
  "services": [{
    "name": "web", "type": "simple", "uid": 70, "gid": 70, "description": "",
    "user": {"name": "web", "group": "web", "home": "/var/empty", "shell": "/bin/nologin"},
    "serviceConfig": {"ExecStart": "/bin/web --port 80", "ExecStartPre": ["/bin/a", "-/bin/b"], "RestartSec": 5,
                      "Restart": "always", "NoNewPrivileges": true, "LimitNOFILE": 1024},
    "stop": {"timeout": 10}, "conditions": {"ConditionPathExists": ["/etc/web"]},
    "listen": [{"type": "stream", "address": "80"}], "after": ["db.service"]
  }, {
    "name": "db", "uid": 71, "gid": 71,
    "user": {"name": "db", "group": "db", "home": "/var/lib/db", "shell": "/bin/nologin"},
    "serviceConfig": {"ExecStart": "/bin/db", "Type": "notify"}
  }],
  "assumptions": [{"id": "a/b", "statement": "s", "source": "src", "guard": "none"}]
}"#;

/// The facts file reads into the structures; fields nothing reads (system,
/// a service's type) are allowed, a missing or mistyped one is not.
#[test]
fn facts_read() {
    let facts: Facts = serde_json::from_str(FACTS).unwrap();
    assert_eq!((facts.host_name.as_str(), facts.network.interface.prefix_length, facts.cpus), ("box", 24, None));
    assert!(facts.firewall.is_none() && facts.volumes.is_empty() && !facts.network.ipv6);
    let services: Vec<Service> = facts.services.iter().map(|fact| Service::new(fact, "box").unwrap()).collect();
    let web = &services[0];
    assert_eq!((web.description.as_str(), web.restart_ms, web.stop_ms, web.no_new_privs), ("web", 5000, 10000, true));
    assert_eq!(web.rlimits, [("NOFILE".to_string(), "1024UL".to_string(), "1024UL".to_string())]);
    assert_eq!((web.pre.len(), web.pre[1].flags.as_slice()), (2, &["NXM_IGNORE_FAILURE"][..]));
    assert_eq!(web.conditions, ["nxm_path_exists(\"/etc/web\")"]);
    assert_eq!((web.after.as_slice(), web.listen[0].port), (&strings(&["db"])[..], 80));
    let order = order_services(services).unwrap();
    assert_eq!(order[0].name, "db");

    let without = |field: &str| {
        let mut value: serde_json::Value = serde_json::from_str(FACTS).unwrap();
        let (holder, field) = match field.strip_prefix("service.") {
            Some(field) => (&mut value["services"][0], field),
            None => (&mut value, field),
        };
        holder.as_object_mut().unwrap().remove(field).unwrap();
        serde_path_to_error::deserialize::<_, Facts>(value).err().map(|error| error.to_string())
    };
    assert_eq!(without("hostName").unwrap(), "missing field `hostName`");
    assert_eq!(without("service.user").unwrap(), "services[0]: missing field `user`");
    assert_eq!(without("service.serviceConfig").unwrap(), "services[0]: missing field `serviceConfig`");
    assert_eq!(without("kernelParams"), None);
    // An account without an id reads, and is refused when the unit is resolved.
    let mut facts: Facts = serde_json::from_str(&FACTS.replace("\"uid\": 70", "\"uid\": null")).unwrap();
    assert_eq!(Service::new(&facts.services[0], "box").unwrap_err(), "service web: user web has no uid");
    facts.services[0].uid = Some(70);
    assert!(Service::new(&facts.services[0], "box").is_ok());
    let mistyped = serde_path_to_error::deserialize::<_, Facts>(&mut serde_json::Deserializer::from_str(
        &FACTS.replace("\"prefixLength\": 24", "\"prefixLength\": \"24\""),
    ));
    assert!(mistyped.err().unwrap().to_string().starts_with("network.interface.prefixLength: invalid type"));
}

/// The manifest carries the closure, each kernel option with its reason, the
/// analysis and every assumption, in that order.
#[test]
fn manifest_written() {
    let facts: Facts = serde_json::from_str(FACTS).unwrap();
    let services: Vec<Service> = facts.services.iter().map(|fact| Service::new(fact, "box").unwrap()).collect();
    let syscalls: Syscalls = serde_json::from_str(
        r#"{"open": false, "numbers": [0, 1, 202], "names": ["read", "write", "futex"], "dynamic": [],
            "stats": {"objects": 9, "executables_reached": 2, "sites_reached": 40, "objects_loaded": 5}, "schema": "x"}"#,
    )
    .unwrap();
    let options = kernel_config(&facts, &services, Some(&syscalls), 0).unwrap();
    let option = |name: &str| options.iter().find(|opt| opt.option == name).map(|opt| opt.value.as_str());
    assert_eq!(option("FUTEX"), Some("y"));
    assert_eq!(option("EPOLL"), None);
    assert_eq!(option("CMDLINE"), Some("\"console=ttyS0 quiet ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off\""));
    let paths = strings(&["/nix/store/b", "/nix/store/a"]);
    let stats = Stats { files: 3, dirs: 2, symlinks: 1, bytes: 10 };
    let manifest = serde_json::to_value(emit_manifest(&facts, &services, &options, &paths, &stats, Some(&syscalls))).unwrap();
    let text = serde_json::to_string(&emit_manifest(&facts, &services, &options, &paths, &stats, Some(&syscalls))).unwrap();
    let at = |key: &str| text.find(&format!("\"{key}\":")).unwrap();
    assert!(at("schema") < at("closure") && at("closure") < at("kernelConfig") && at("systemCalls") < at("assumptions"));
    assert_eq!(manifest["schema"], "nixamura.manifest/v2");
    assert_eq!(manifest["closure"]["storePaths"], serde_json::json!(["/nix/store/a", "/nix/store/b"]));
    assert_eq!(manifest["closure"]["bytes"], 10);
    assert_eq!(manifest["kernelConfig"][0], serde_json::json!({"option": "CONFIG_64BIT", "value": "y", "reason": "platform qemu-x86_64"}));
    assert_eq!(manifest["systemCalls"]["system_calls_kept"], serde_json::json!(["read", "write", "futex"]));
    assert_eq!(manifest["systemCalls"]["analysed_objects"], 9);
    let assumptions = manifest["assumptions"].as_array().unwrap();
    assert_eq!(assumptions[0]["id"], "service-set");
    assert_eq!(assumptions[0]["class"], "static");
    assert_eq!(
        assumptions.last().unwrap(),
        &serde_json::json!({"id": "a/b", "class": "acknowledged", "statement": "s", "source": "src", "guard": "none"})
    );
    // Without an analysis the kernel keeps every call and the manifest says so.
    let manifest = serde_json::to_value(emit_manifest(&facts, &services, &options, &paths, &stats, None)).unwrap();
    assert!(manifest["systemCalls"].is_null());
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
