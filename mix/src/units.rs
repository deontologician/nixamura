//! mix-units: the commands a configuration's services run, as the image's
//! init runs them, one JSON object each.
//!
//!   mix-units FACTS.json
//!
//! It reads the facts with the generator's own code (tools/src/gen), so the
//! arguments and the environment are exactly the ones the image's init
//! passes. Each object has: service, label (pre0, start0, post0, ...),
//! argv, env, uid, gid, cwd (or null) and rlimits.

#[path = "../../tools/src/gen/json.rs"]
#[allow(dead_code)]
pub mod json;
#[path = "../../tools/src/gen/py.rs"]
#[allow(dead_code)]
pub mod py;
#[path = "../../tools/src/gen/unit.rs"]
#[allow(dead_code)]
mod unit;

use json::Json;

fn run() -> Result<(), String> {
    let path = std::env::args().nth(1).ok_or("usage: mix-units FACTS.json")?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let facts = json::parse(&text).map_err(|e| format!("{path}: {e}"))?;
    let host = py::to_str(facts.at("hostName")?);
    let mut services = Vec::new();
    for fact in facts.at("services")?.items() {
        services.push(unit::Service::new(fact, &host)?);
    }
    let services = unit::order_services(services)?;
    let mut out = Vec::new();
    for svc in &services {
        let env: Vec<Json> = svc.env.iter().map(|(k, v)| Json::str(format!("{k}={v}"))).collect();
        for (kind, commands) in [("pre", &svc.pre), ("start", &svc.start), ("post", &svc.post)] {
            for (n, cmd) in commands.iter().enumerate() {
                let privileged = cmd.flags.contains(&"NXM_PRIVILEGED");
                // With "@" the first word is the file and the second the name it is given.
                let skip = usize::from(cmd.flags.contains(&"NXM_ARGV0"));
                out.push(Json::object([
                    ("service", Json::str(svc.name.clone())),
                    ("label", Json::str(format!("{kind}{n}"))),
                    ("file", Json::str(cmd.argv[0].clone())),
                    ("argv", Json::Array(cmd.argv[skip..].iter().map(|a| Json::str(a.clone())).collect())),
                    ("env", Json::Array(env.clone())),
                    ("uid", Json::Int(if privileged { 0 } else { svc.uid as i128 })),
                    ("gid", Json::Int(if privileged { 0 } else { svc.gid as i128 })),
                    ("cwd", svc.cwd.clone().map(Json::str).unwrap_or(Json::Null)),
                    (
                        "rlimits",
                        Json::Array(svc.rlimits.iter().map(|(r, s, h)| Json::Array(vec![Json::str(r.clone()), Json::str(s.clone()), Json::str(h.clone())])).collect()),
                    ),
                ]));
            }
        }
    }
    println!("{}", json::dumps(&Json::Array(out)));
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("mix-units: {e}");
        std::process::exit(1);
    }
}
