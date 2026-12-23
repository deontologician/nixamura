// SPDX-License-Identifier: GPL-2.0
//! Unit settings resolved to values: the part of systemd that runs at build
//! time here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::json::Json;
use super::py;

// include/uapi/linux/capability.h
const CAPABILITIES: &str = "
CAP_CHOWN CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH CAP_FOWNER CAP_FSETID CAP_KILL
CAP_SETGID CAP_SETUID CAP_SETPCAP CAP_LINUX_IMMUTABLE CAP_NET_BIND_SERVICE
CAP_NET_BROADCAST CAP_NET_ADMIN CAP_NET_RAW CAP_IPC_LOCK CAP_IPC_OWNER
CAP_SYS_MODULE CAP_SYS_RAWIO CAP_SYS_CHROOT CAP_SYS_PTRACE CAP_SYS_PACCT
CAP_SYS_ADMIN CAP_SYS_BOOT CAP_SYS_NICE CAP_SYS_RESOURCE CAP_SYS_TIME
CAP_SYS_TTY_CONFIG CAP_MKNOD CAP_LEASE CAP_AUDIT_WRITE CAP_AUDIT_CONTROL
CAP_SETFCAP CAP_MAC_OVERRIDE CAP_MAC_ADMIN CAP_SYSLOG CAP_WAKE_ALARM
CAP_BLOCK_SUSPEND CAP_AUDIT_READ CAP_PERFMON CAP_BPF CAP_CHECKPOINT_RESTORE
";

/// systemd's default TimeoutStopSec.
pub const DEFAULT_STOP_MS: u64 = 90_000;

/// systemd's default RestartSec.
pub const DEFAULT_RESTART_MS: u64 = 100;

// include/uapi/asm-generic/resource.h, by systemd's Limit<NAME>= spelling.
const RLIMITS: [&str; 16] = [
    "CPU", "FSIZE", "DATA", "STACK", "CORE", "RSS", "NPROC", "NOFILE", "MEMLOCK", "AS", "LOCKS", "SIGPENDING",
    "MSGQUEUE", "NICE", "RTPRIO", "RTTIME",
];

pub const NOTIFY_DIR: &str = "/run/nixamura";

const CONDITIONS: [(&str, &str); 3] = [
    ("ConditionPathExists", "nxm_path_exists"),
    ("ConditionPathIsDirectory", "nxm_path_is_directory"),
    ("ConditionFileNotEmpty", "nxm_file_not_empty"),
];

// <Kind>Directory= settings and where systemd puts them.
const DIRECTORY_KINDS: [(&str, &str, &str); 5] = [
    ("RuntimeDirectory", "/run", "RUNTIME_DIRECTORY"),
    ("StateDirectory", "/var/lib", "STATE_DIRECTORY"),
    ("CacheDirectory", "/var/cache", "CACHE_DIRECTORY"),
    ("LogsDirectory", "/var/log", "LOGS_DIRECTORY"),
    ("ConfigurationDirectory", "/etc", "CONFIGURATION_DIRECTORY"),
];

/// What each %-specifier stands for, by its letter.
pub type Specifiers = HashMap<char, String>;

/// A setting that may be one value or a list of them, as a list.
fn as_list(value: Option<Json>) -> Vec<Json> {
    match value {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => items,
        Some(single) => vec![single],
    }
}

/// Resolve systemd %-specifiers. All of them are static facts here.
pub fn expand_specifiers(text: &str, spec: &Specifiers, where_: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let key = chars.next();
        match key.and_then(|key| spec.get(&key)) {
            Some(value) => out.push_str(value),
            None => {
                let key = key.map(String::from).unwrap_or_default();
                return Err(format!("{where_}: specifier %{key} is not supported"));
            }
        }
    }
    Ok(out)
}

fn escape(ch: char) -> Option<char> {
    Some(match ch {
        'n' => '\n',
        't' => '\t',
        's' => ' ',
        '\\' | '"' | '\'' | '$' | ';' => ch,
        _ => return None,
    })
}

/// Compile one systemd Exec* line into (argv, flags).
///
/// systemd would parse this line every time the unit starts: strip the
/// prefixes, resolve specifiers, substitute environment variables, split
/// words. All of its inputs are static, so it is done once, here. Anything
/// that depends on run-time state ($MAINPID, a variable the unit does not
/// set) is an error.
///
/// Without `spec`, only `%%` is resolved.
pub fn parse_command(
    text: &str,
    where_: &str,
    env: &BTreeMap<String, String>,
    spec: Option<&Specifiers>,
) -> Result<(Vec<String>, Vec<&'static str>), String> {
    let mut flags = BTreeSet::new();
    let mut text = text;
    while let Some(prefix) = text.chars().next().filter(|c| "@-:+!|".contains(*c)) {
        match prefix {
            '-' => flags.insert("NXM_IGNORE_FAILURE"),
            '+' => flags.insert("NXM_PRIVILEGED"),
            // The first word is the program, the second its argv[0].
            '@' => flags.insert("NXM_ARGV0"),
            _ => {
                let prefix = py::repr(&prefix.to_string());
                return Err(format!("{where_}: executable prefix {prefix} is not supported"));
            }
        };
        text = &text[1..];
    }
    let only_percent = Specifiers::from([('%', "%".to_string())]);
    let text = expand_specifiers(text, spec.unwrap_or(&only_percent), where_)?;

    let lookup = |name: &str| {
        env.get(name)
            .ok_or_else(|| format!("{where_}: ${name} is not set by the unit, so its value is not static"))
    };

    let text: Vec<char> = text.chars().collect();
    let mut argv = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    // Whether a word has begun: an empty pair of quotes is a word too.
    let mut have = false;
    let mut i = 0;
    while i < text.len() {
        let ch = text[i];
        i += 1;
        if ch == '\\' {
            let next = text.get(i).copied();
            if next == Some('\n') {
                i += 1;
                continue;
            }
            let Some(escaped) = next.and_then(escape) else {
                let next = next.map(String::from).unwrap_or_default();
                return Err(format!("{where_}: escape \\{next} is not supported"));
            };
            word.push(escaped);
            have = true;
            i += 1;
        } else if ch == '$' && quote != Some('\'') {
            if text.get(i) == Some(&'$') {
                word.push('$');
                have = true;
                i += 1;
            } else if text.get(i) == Some(&'{') {
                let Some(end) = text[i..].iter().position(|c| *c == '}').map(|offset| i + offset) else {
                    return Err(format!("{where_}: unterminated ${{"));
                };
                let name: String = text[i + 1..end].iter().collect();
                word.push_str(lookup(&name)?);
                have = true;
                i = end + 1;
            } else {
                let len = py::identifier_len(&text[i..]);
                let whole = len > 0
                    && !have
                    && quote.is_none()
                    && (i + len == text.len() || py::is_space(text[i + len]));
                if !whole {
                    // systemd leaves a $ that is not a whole word alone.
                    word.push('$');
                    have = true;
                } else {
                    let name: String = text[i..i + len].iter().collect();
                    argv.extend(py::split(lookup(&name)?).map(String::from));
                    i += len;
                }
            }
        } else if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else {
                word.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            have = true;
        } else if py::is_space(ch) {
            if have {
                argv.push(std::mem::take(&mut word));
            }
            have = false;
        } else {
            word.push(ch);
            have = true;
        }
    }
    if quote.is_some() {
        return Err(format!("{where_}: unterminated quote"));
    }
    if have {
        argv.push(word);
    }
    if argv.iter().any(|arg| arg == ";") {
        return Err(format!("{where_}: ';' command separators are not supported"));
    }
    if !argv.first().is_some_and(|program| program.starts_with('/')) {
        return Err(format!("{where_}: command must start with an absolute path"));
    }
    Ok((argv, flags.into_iter().collect()))
}

/// An Exec* setting as a list of lines; an empty line resets the list.
pub fn exec_lines(value: Option<Json>) -> Vec<String> {
    let mut lines = Vec::new();
    for line in as_list(value) {
        let line = py::to_str(&line);
        if py::strip(&line).is_empty() {
            lines.clear();
        } else {
            lines.push(line);
        }
    }
    lines
}

/// systemd time span -> milliseconds (plain numbers are seconds).
pub fn parse_duration_ms(value: &Json, where_: &str) -> Result<u64, String> {
    // The whole of the text must be: number, optional unit, with optional
    // spaces around each.
    fn split(text: &str) -> Option<(f64, &str)> {
        let text = py::strip(text);
        let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
        let mut len = digits(text);
        if len == 0 {
            return None;
        }
        if let Some(fraction) = text[len..].strip_prefix('.') {
            if digits(fraction) == 0 {
                return None;
            }
            len += 1 + digits(fraction);
        }
        let unit = py::strip(&text[len..]);
        // No space may split the unit, and a space after the number is only
        // allowed before a unit or the end, which strip() already covers.
        if !unit.bytes().all(|b| b.is_ascii_lowercase()) {
            return None;
        }
        Some((text[..len].parse().ok()?, unit))
    }

    let text = py::to_str(value);
    let scale = |unit: &str| {
        Some(match unit {
            "" | "s" | "sec" => 1000.0,
            "ms" => 1.0,
            "min" | "m" => 60000.0,
            "h" => 3600000.0,
            _ => return None,
        })
    };
    split(&text)
        .and_then(|(number, unit)| Some((number * scale(unit)?) as u64))
        .ok_or_else(|| format!("{where_}: cannot parse time span {}", py::value_repr(value)))
}

pub fn parse_mode(value: &Json, where_: &str) -> Result<u32, String> {
    let text = py::to_str(value);
    if !(3..=4).contains(&text.len()) || !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(format!("{where_}: cannot parse mode {}", py::value_repr(value)));
    }
    Ok(u32::from_str_radix(&text, 8).expect("checked to be octal digits"))
}

pub fn parse_caps(value: Option<Json>, where_: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for item in as_list(value) {
        names.extend(py::split(&py::to_str(&item)).map(str::to_uppercase));
    }
    for name in &names {
        if !py::split(CAPABILITIES).any(|known| known == name) {
            return Err(format!("{where_}: unknown or unsupported capability {}", py::repr(name)));
        }
    }
    Ok(names)
}

/// Limit<NAME>= value -> (soft, hard) as C expressions.
fn parse_rlimit(value: &Json, where_: &str) -> Result<(String, String), String> {
    let bad = || format!("{where_}: cannot parse limit {}", py::value_repr(value));
    let one = |text: &str| {
        let text = py::strip(text);
        if text == "infinity" {
            Ok("RLIM_INFINITY".to_string())
        } else if py::is_digits(text) {
            Ok(format!("{text}UL"))
        } else {
            Err(bad())
        }
    };
    let text = py::to_str(value);
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 2 {
        return Err(bad());
    }
    Ok((one(parts[0])?, one(parts[parts.len() - 1])?))
}

/// SuccessExitStatus= and friends, as C conditions on the wait status.
///
/// Numeric exit codes and signal names; systemd's symbolic exit names
/// (TEMPFAIL and so on) are refused.
fn parse_statuses(value: Option<Json>, where_: &str) -> Result<Vec<String>, String> {
    let mut tests = Vec::new();
    for item in as_list(value) {
        for word in py::split(&py::to_str(&item)) {
            let code = word.parse::<u64>().ok().filter(|code| py::is_digits(word) && *code <= 255);
            let signal = word
                .strip_prefix("SIG")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()));
            if let Some(code) = code {
                tests.push(format!("nxm_exited(status, {code})"));
            } else if signal {
                tests.push(format!("nxm_signaled(status, {word})"));
            } else {
                return Err(format!("{where_}: cannot parse exit status {}", py::repr(word)));
            }
        }
    }
    Ok(tests)
}

/// Environment= entries: plain NAME=value words, no quoting.
fn parse_assignments(items: &[String], where_: &str) -> Result<Vec<(String, String)>, String> {
    let mut env = Vec::new();
    for item in items {
        for word in py::split(item) {
            let assignment = word.split_once('=').filter(|(name, value)| {
                py::is_identifier(name) && !value.chars().any(|c| matches!(c, '"' | '\'' | '\\' | '$'))
            });
            let Some((name, value)) = assignment else {
                return Err(format!("{where_}: cannot parse environment assignment {}", py::repr(word)));
            };
            env.push((name.to_string(), value.to_string()));
        }
    }
    Ok(env)
}

/// EnvironmentFile=: read now, because the file is part of the closure.
///
/// A file outside the Nix store would be read when the service starts, and
/// something could write it before then, so its content is not a static fact.
fn read_environment_file(path: &str, where_: &str) -> Result<Vec<(String, String)>, String> {
    let path = path.trim_start_matches('-');
    if !path.starts_with("/nix/store/") {
        return Err(format!("{where_}: EnvironmentFile={path} is outside the Nix store, so it is not static"));
    }
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let mut env = Vec::new();
    // A lone carriage return ends a line too, as when Python reads text.
    for raw in text.split(['\n', '\r']) {
        let line = py::strip(raw);
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let bad = || format!("{where_}: cannot parse line in {path}: {}", py::repr(line));
        let (name, mut value) = line.split_once('=').filter(|(name, _)| py::is_identifier(name)).ok_or_else(bad)?;
        let first = value.chars().next();
        if value.chars().count() >= 2 && first == value.chars().last() && matches!(first, Some('\'' | '"')) {
            value = &value[1..value.len() - 1];
        } else if value.chars().any(|c| py::is_space(c) || matches!(c, '"' | '\'' | '\\')) {
            return Err(bad());
        }
        env.push((name.to_string(), value.to_string()));
    }
    Ok(env)
}

pub fn c_string(text: &str) -> String {
    let mut out = String::from("\"");
    for byte in text.bytes() {
        match byte {
            b'"' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            32..=126 => out.push(byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out.push('"');
    out
}

pub fn c_ident(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

#[derive(Clone, Debug)]
pub struct Command {
    pub argv: Vec<String>,
    pub flags: Vec<&'static str>,
}

/// The account a service runs as.
#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub group: String,
    pub home: String,
    pub shell: String,
}

/// A supplementary group of a service.
#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    pub gid: i64,
}

/// A credential of a service: a file fixed at build time.
#[derive(Clone, Debug)]
pub enum Credential {
    /// SetCredential=: the content is in the unit.
    Literal { name: String, content: String },
    /// LoadCredential=: the content is a file in the Nix store.
    File { name: String, source: String },
}

/// One appliance service, with every unit setting resolved to a value.
#[derive(Clone, Debug)]
pub struct Service {
    pub name: String,
    pub ident: String,
    pub description: String,
    pub after: Vec<String>,
    pub requires: Vec<String>,
    pub uid: i64,
    pub gid: i64,
    pub groups: Vec<Group>,
    pub user: User,
    /// simple, notify, oneshot or forking.
    pub kind: String,
    pub restart: String,
    pub success: Vec<String>,
    pub no_restart: Vec<String>,
    pub restart_ms: u64,
    /// KillSignal, as the kernel's name for it.
    pub stop_signal: String,
    /// TimeoutStopSec in milliseconds; 0 waits for ever.
    pub stop_ms: u64,
    pub umask: u32,
    pub ambient: Vec<String>,
    /// None when the unit does not set CapabilityBoundingSet=.
    pub bounding: Option<Vec<String>>,
    pub no_new_privs: bool,
    pub nice: Option<i64>,
    pub oom_score_adj: Option<i64>,
    pub cwd: Option<String>,
    pub cwd_optional: bool,
    /// RootDirectory=, with what is bound into it.
    pub root: Option<Root>,
    /// (name, soft, hard)
    pub rlimits: Vec<(String, String, String)>,
    /// (path, mode); no mode for a parent systemd creates root-owned, 0755.
    pub dirs: Vec<(String, Option<u32>)>,
    pub env: BTreeMap<String, String>,
    pub credentials: Vec<Credential>,
    pub credentials_dir: String,
    pub notify_path: String,
    /// What the unit's socket unit listens on, in descriptor order.
    pub listen: Vec<Listen>,
    /// Accept=true: one process of the unit for each connection.
    pub accept: bool,
    pub pre: Vec<Command>,
    pub start: Vec<Command>,
    pub post: Vec<Command>,
    /// A oneshot: done when its commands have run, and not supervised.
    pub waited: bool,
    /// Type=forking: started when its launcher exits; what the launcher
    /// leaves running is supervised.
    pub forking: bool,
    /// C expressions, all of which must hold.
    pub conditions: Vec<String>,
    pub argv: Vec<String>,
    /// Another unit is ordered after this one. Set by order_services.
    pub sync: bool,
}

/// One ListenStream= or ListenDatagram= of a socket unit.
#[derive(Clone, Debug, PartialEq)]
pub struct Listen {
    pub stream: bool,
    /// "NXM_LISTEN_ANY", "AF_INET", "AF_INET6" or "AF_UNIX".
    pub family: &'static str,
    /// An address, a path for AF_UNIX, or nothing for any address.
    pub host: Option<String>,
    pub port: u16,
}

impl Listen {
    /// systemd.socket(5): a path, a port, "address:port" or "[address]:port".
    pub fn parse(stream: bool, text: &str) -> Result<Listen, String> {
        let port = |p: &str| p.parse::<u16>().ok().filter(|p| *p != 0);
        let made = |family, host: Option<&str>, port| Listen { stream, family, host: host.map(str::to_string), port };
        if text.starts_with('/') {
            return Ok(made("AF_UNIX", Some(text), 0));
        }
        if let Some(port) = port(text) {
            return Ok(made("NXM_LISTEN_ANY", None, port));
        }
        if let Some((host, p)) = text.strip_prefix('[').and_then(|rest| rest.split_once("]:")) {
            if let (Ok(_), Some(port)) = (host.parse::<std::net::Ipv6Addr>(), port(p)) {
                return Ok(made("AF_INET6", Some(host), port));
            }
        } else if let Some((host, p)) = text.rsplit_once(':') {
            if let (Ok(_), Some(port)) = (host.parse::<std::net::Ipv4Addr>(), port(p)) {
                return Ok(made("AF_INET", Some(host), port));
            }
        }
        Err(format!("a socket unit listening on {text:?} is not supported (a path, a port, or an address and a port)"))
    }
}

#[derive(Clone, Debug)]
pub struct Bind {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    pub optional: bool,
}

#[derive(Clone, Debug)]
pub struct Root {
    pub dir: String,
    /// RootDirectoryStartOnly=: the main command only.
    pub start_only: bool,
    pub binds: Vec<Bind>,
}

/// The names in a list of units, without the ".service" suffix.
fn unit_names(value: Option<&Json>) -> Vec<String> {
    let items = value.map(Json::items).unwrap_or_default();
    items.iter().map(py::to_str).map(|unit| unit.strip_suffix(".service").unwrap_or(&unit).to_string()).collect()
}

impl Service {
    pub fn new(fact: &Json, host: &str) -> Result<Service, String> {
        let name = py::to_str(fact.at("name")?);
        let ident = c_ident(&name);
        let description = fact.get("description").filter(|d| py::truthy(d)).map(py::to_str).unwrap_or(name.clone());
        let (uid, gid) = (fact.int_at("uid")?, fact.int_at("gid")?);
        let mut groups = Vec::new();
        for group in fact.get("groups").map(Json::items).unwrap_or_default() {
            groups.push(Group { name: py::to_str(group.at("name")?), gid: group.int_at("gid")? });
        }
        let user = fact.at("user")?;
        let user = User {
            name: py::to_str(user.at("name")?),
            group: py::to_str(user.at("group")?),
            home: py::to_str(user.at("home")?),
            shell: py::to_str(user.at("shell")?),
        };
        // Settings are taken out as they are understood; what is left at the
        // end is an error.
        let mut sc: BTreeMap<String, Json> = fact.at("serviceConfig")?.pairs().iter().cloned().collect();
        let where_ = format!("service {name}");
        let where_ = where_.as_str();
        let (prefix, instance) = name.split_once('@').unwrap_or((&name, ""));
        let mut spec = Specifiers::from(
            [
                ('%', "%"),
                ('N', name.as_str()),
                ('p', prefix),
                ('i', instance),
                ('t', "/run"),
                ('S', "/var/lib"),
                ('C', "/var/cache"),
                ('L', "/var/log"),
                ('E', "/etc"),
                ('T', "/tmp"),
                ('V', "/var/tmp"),
                ('H', host),
            ]
            .map(|(key, value)| (key, value.to_string())),
        );
        spec.insert('n', format!("{name}.service"));

        let has_start = sc.get("ExecStart").is_some_and(py::truthy);
        let mut kind = match sc.remove("Type").filter(py::truthy) {
            Some(kind) => py::to_str(&kind),
            None => if has_start { "simple" } else { "oneshot" }.to_string(),
        };
        if kind == "exec" || kind == "idle" {
            kind = "simple".into();
        }
        if kind == "notify-reload" {
            kind = "notify".into();
        }
        // No bus runs in the image (an acknowledged assumption), so there
        // is no name to wait for: started when its program starts.
        if kind == "dbus" {
            kind = "simple".into();
            sc.remove("BusName");
        }
        if !["simple", "notify", "oneshot", "forking"].contains(&kind.as_str()) {
            return Err(format!("{where_}: Type={kind} is not supported"));
        }
        // A forking unit is supervised through the processes its launcher
        // leaves behind, so PIDFile is not needed.
        for ignored in [
            "NotifyAccess",
            "PIDFile",
            "RemainAfterExit",
            "RuntimeDirectoryPreserve",
            "User",
            "Group",
            "SupplementaryGroups",
        ] {
            sc.remove(ignored);
        }

        let restart = sc.remove("Restart").map(|value| py::to_str(&value)).unwrap_or("no".into());
        if !["no", "always", "on-failure", "on-success", "on-abnormal", "on-abort"].contains(&restart.as_str()) {
            return Err(format!("{where_}: Restart={restart} is not supported"));
        }
        let success = parse_statuses(sc.remove("SuccessExitStatus"), where_)?;
        let no_restart = parse_statuses(sc.remove("RestartPreventExitStatus"), where_)?;
        let restart_ms = match sc.remove("RestartSec") {
            Some(value) => parse_duration_ms(&value, &format!("{where_}: RestartSec"))?,
            None => DEFAULT_RESTART_MS,
        };

        let stop = fact.get("stop");
        let stop_signal = {
            let text = stop.and_then(|s| s.get("signal")).map(py::to_str).unwrap_or("SIGTERM".into());
            let name = text.strip_prefix("SIG").unwrap_or(&text).to_string();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
                return Err(format!("{where_}: KillSignal={text} is not a signal name"));
            }
            format!("SIG{name}")
        };
        let stop_ms = match stop.and_then(|s| s.get("timeout")) {
            Some(value) if py::strip(&py::to_str(value)) == "infinity" => 0,
            Some(value) => parse_duration_ms(value, &format!("{where_}: TimeoutStopSec"))?,
            None => DEFAULT_STOP_MS,
        };

        let umask = parse_mode(&sc.remove("UMask").unwrap_or(Json::str("0022")), &format!("{where_}: UMask"))?;
        let ambient = parse_caps(sc.remove("AmbientCapabilities"), where_)?;
        let bounding = match sc.remove("CapabilityBoundingSet") {
            Some(value) => Some(parse_caps(Some(value), where_)?),
            None => None,
        };
        let no_new_privs = sc.remove("NoNewPrivileges").is_some_and(|value| py::truthy(&value));
        let nice = sc.remove("Nice").map(|value| py::to_int(&value)).transpose()?;
        let oom_score_adj = sc.remove("OOMScoreAdjust").map(|value| py::to_int(&value)).transpose()?;

        let mut cwd = None;
        let mut cwd_optional = false;
        if let Some(value) = sc.remove("WorkingDirectory").filter(|value| *value != Json::Null) {
            let mut dir = expand_specifiers(&py::to_str(&value), &spec, where_)?;
            if let Some(rest) = dir.strip_prefix('-') {
                dir = rest.to_string();
                cwd_optional = true;
            }
            if dir == "~" {
                dir = user.home.clone();
            }
            if !dir.starts_with('/') {
                return Err(format!("{where_}: WorkingDirectory={dir} must be an absolute path"));
            }
            cwd = Some(dir);
        }
        let mut rlimits = Vec::new();
        let limits: Vec<String> = sc.keys().filter(|key| key.starts_with("Limit")).cloned().collect();
        for key in limits {
            let resource = &key[5..];
            if !RLIMITS.contains(&resource) {
                return Err(format!("{where_}: {key} is not a known resource limit"));
            }
            let value = sc.remove(&key).expect("the key was just listed");
            let (soft, hard) = parse_rlimit(&value, &format!("{where_}: {key}"))?;
            rlimits.push((resource.to_string(), soft, hard));
        }

        // Environment, in systemd's order of precedence: EnvironmentFile=
        // overrides Environment=, which overrides the manager's defaults.
        let mut dirs = Vec::new();
        let mut env = BTreeMap::new();
        for (key, value) in fact.get("environment").map(Json::pairs).unwrap_or_default() {
            env.insert(key.clone(), py::to_str(value));
        }
        let mut assignments = Vec::new();
        for assignment in as_list(sc.remove("Environment")) {
            assignments.push(expand_specifiers(&py::to_str(&assignment), &spec, where_)?);
        }
        env.extend(parse_assignments(&assignments, where_)?);
        for path in exec_lines(sc.remove("EnvironmentFile")) {
            env.extend(read_environment_file(&path, where_)?);
        }
        if fact.get("explicitUser").is_some_and(py::truthy) {
            // systemd sets these for a service that names a User=.
            env.entry("USER".into()).or_insert(user.name.clone());
            env.entry("LOGNAME".into()).or_insert(user.name.clone());
            env.entry("HOME".into()).or_insert(user.home.clone());
            env.entry("SHELL".into()).or_insert(user.shell.clone());
        }
        for (key, base, var) in DIRECTORY_KINDS {
            let listed: Vec<String> = as_list(sc.remove(key)).iter().map(py::to_str).collect();
            let listed = listed.join(" ");
            let names: Vec<&str> = py::split(&listed).collect();
            let mode_key = format!("{key}Mode");
            let mode = parse_mode(&sc.remove(&mode_key).unwrap_or(Json::str("0755")), &format!("{where_}: {mode_key}"))?;
            for name in &names {
                let parts: Vec<&str> = name.split('/').collect();
                if parts.iter().any(|part| ["", ".", ".."].contains(part)) || name.contains(':') {
                    return Err(format!("{where_}: {key}={name} is not supported"));
                }
                // systemd creates missing parents root-owned, mode 0755.
                for depth in 1..parts.len() {
                    dirs.push((format!("{base}/{}", parts[..depth].join("/")), None));
                }
                dirs.push((format!("{base}/{name}"), Some(mode)));
            }
            if !names.is_empty() {
                let paths: Vec<String> = names.iter().map(|name| format!("{base}/{name}")).collect();
                env.insert(var.to_string(), paths.join(":"));
            }
        }
        // RootDirectory= and the bind mounts into it. The mount points are
        // made in the image; the mounts themselves are made in a private
        // mount namespace each time a process of the unit starts.
        let start_only = sc.remove("RootDirectoryStartOnly").is_some_and(|value| py::truthy(&value));
        let api = sc.remove("MountAPIVFS").is_some_and(|value| py::truthy(&value));
        let mut binds = Vec::new();
        if api {
            for dir in ["/proc", "/sys", "/dev", "/run"] {
                binds.push(Bind { source: dir.into(), target: dir.into(), read_only: false, optional: false });
            }
        }
        for (key, read_only) in [("BindPaths", false), ("BindReadOnlyPaths", true)] {
            for item in as_list(sc.remove(key)) {
                let item = expand_specifiers(&py::to_str(&item), &spec, where_)?;
                let (optional, item) = match item.strip_prefix('-') {
                    Some(rest) => (true, rest.to_string()),
                    None => (false, item),
                };
                let parts: Vec<&str> = item.split(':').collect();
                let (source, target) = match parts[..] {
                    [source] => (source, source),
                    [source, target] | [source, target, "rbind"] => (source, target),
                    _ => return Err(format!("{where_}: {key}={item} is not supported")),
                };
                let plain = |path: &str| path.starts_with('/') && !path.split('/').any(|part| part == "." || part == "..");
                if !plain(source) || !plain(target) {
                    return Err(format!("{where_}: {key}={item} must name absolute paths"));
                }
                binds.push(Bind { source: source.into(), target: target.trim_end_matches('/').into(), read_only, optional });
            }
        }
        let mut root = None;
        match sc.remove("RootDirectory").filter(|value| *value != Json::Null) {
            Some(value) => {
                let dir = expand_specifiers(&py::to_str(&value), &spec, where_)?;
                let dir = dir.trim_end_matches('/').to_string();
                if !dir.starts_with('/') || dir.is_empty() {
                    return Err(format!("{where_}: RootDirectory={dir} must be an absolute path other than /"));
                }
                // The programs, and every path the build fixed, are in the
                // store: it has to be the same store inside the root.
                if !binds.iter().any(|b| b.source == b.target && !b.optional && ["/", "/nix", "/nix/store"].contains(&b.target.as_str())) {
                    return Err(format!("{where_}: RootDirectory={dir} without /nix/store bound into it is not supported"));
                }
                for bind in &binds {
                    let parts: Vec<&str> = bind.target.split('/').filter(|part| !part.is_empty()).collect();
                    for depth in 1..=parts.len() {
                        dirs.push((format!("{dir}/{}", parts[..depth].join("/")), None));
                    }
                }
                root = Some(Root { dir, start_only, binds });
            }
            None if !binds.is_empty() || start_only => {
                return Err(format!("{where_}: bind mounts without RootDirectory= are not supported"));
            }
            None => {}
        }

        // Credentials are files fixed at build time, so they go in the image.
        let mut credentials = Vec::new();
        for item in as_list(sc.remove("SetCredential")) {
            let item = py::to_str(&item);
            match item.split_once(':') {
                Some((name, content)) if !name.contains('/') => {
                    credentials.push(Credential::Literal { name: name.into(), content: content.into() })
                }
                _ => return Err(format!("{where_}: cannot parse SetCredential={item}")),
            }
        }
        for item in as_list(sc.remove("LoadCredential")) {
            let item = py::to_str(&item);
            match item.split_once(':') {
                Some((name, source)) if !name.contains('/') && source.starts_with("/nix/store/") => {
                    credentials.push(Credential::File { name: name.into(), source: source.into() })
                }
                _ => {
                    return Err(format!(
                        "{where_}: LoadCredential={item}: only a credential read from the Nix store is static"
                    ))
                }
            }
        }
        let mut credentials_dir = String::new();
        if !credentials.is_empty() {
            credentials_dir = format!("/run/credentials/{name}.service");
            env.insert("CREDENTIALS_DIRECTORY".into(), credentials_dir.clone());
        }
        let mut listen = Vec::new();
        for entry in fact.get("listen").map(Json::items).unwrap_or_default() {
            let stream = py::to_str(entry.at("type")?) == "stream";
            listen.push(Listen::parse(stream, &py::to_str(entry.at("address")?)).map_err(|e| format!("{where_}: {e}"))?);
        }
        let accept = fact.get("accept").is_some_and(py::truthy);
        if accept && (kind != "simple" || restart != "no") {
            return Err(format!("{where_}: a per-connection service must be Type=simple without Restart="));
        }
        if !listen.is_empty() && kind != "simple" && kind != "notify" {
            return Err(format!("{where_}: a socket unit with Type={kind} is not supported"));
        }
        let mut notify_path = String::new();
        if kind == "notify" {
            notify_path = format!("{NOTIFY_DIR}/{ident}");
            env.insert("NOTIFY_SOCKET".into(), notify_path.clone());
        }

        let mut commands = |key: &str| -> Result<Vec<Command>, String> {
            let mut list = Vec::new();
            for line in exec_lines(sc.remove(key)) {
                let (argv, flags) = parse_command(&line, &format!("{where_}: {key}"), &env, Some(&spec))?;
                list.push(Command { argv, flags });
            }
            Ok(list)
        };
        let mut pre = commands("ExecStartPre")?;
        let start = commands("ExecStart")?;
        let mut post = commands("ExecStartPost")?;
        if sc.remove("PermissionsStartOnly").is_some_and(|value| py::truthy(&value)) {
            // Deprecated spelling of a "+" prefix on every other command.
            for command in pre.iter_mut().chain(post.iter_mut()) {
                let mut flags: BTreeSet<&str> = command.flags.iter().copied().collect();
                flags.insert("NXM_PRIVILEGED");
                command.flags = flags.into_iter().collect();
            }
        }
        if kind != "oneshot" && start.len() != 1 {
            return Err(format!("{where_}: exactly one ExecStart is required for Type={kind}"));
        }
        let waited = kind == "oneshot";
        let forking = kind == "forking";
        if (waited || forking) && root.as_ref().is_some_and(|root| root.start_only) {
            return Err(format!("{where_}: RootDirectoryStartOnly= with Type={kind} is not supported"));
        }
        if waited && restart != "no" {
            return Err(format!("{where_}: Restart= with Type={kind} is not supported"));
        }

        let mut conditions = Vec::new();
        let mut any_of = Vec::new();
        let mut by_key: Vec<&(String, Json)> = fact.get("conditions").map(Json::pairs).unwrap_or_default().iter().collect();
        by_key.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, values) in by_key {
            let Some((_, test)) = CONDITIONS.iter().find(|(name, _)| name == key) else {
                return Err(format!("{where_}: {key} is not supported"));
            };
            for value in as_list(Some(values.clone())) {
                let value = py::to_str(&value);
                let (triggering, value) = match value.strip_prefix('|') {
                    Some(rest) => (true, rest),
                    None => (false, value.as_str()),
                };
                let (negate, value) = match value.strip_prefix('!') {
                    Some(rest) => ("!", rest),
                    None => ("", value),
                };
                let value = expand_specifiers(value, &spec, where_)?;
                if !value.starts_with('/') {
                    return Err(format!("{where_}: {key}={value} must be an absolute path"));
                }
                let expr = format!("{negate}{test}({})", c_string(&value));
                if triggering {
                    any_of.push(expr);
                } else {
                    conditions.push(expr);
                }
            }
        }
        if !any_of.is_empty() {
            conditions.push(format!("({})", any_of.join(" || ")));
        }
        let argv = start.first().map(|command| command.argv.clone()).unwrap_or_default();

        if !sc.is_empty() {
            let left: Vec<&str> = sc.keys().map(String::as_str).collect();
            return Err(format!("{where_}: settings not understood: {}", left.join(", ")));
        }

        Ok(Service {
            after: unit_names(fact.get("after")),
            requires: unit_names(fact.get("requires")),
            name,
            ident,
            description,
            uid,
            gid,
            groups,
            user,
            kind,
            restart,
            success,
            no_restart,
            restart_ms,
            stop_signal,
            stop_ms,
            umask,
            ambient,
            bounding,
            no_new_privs,
            nice,
            oom_score_adj,
            cwd,
            cwd_optional,
            root,
            rlimits,
            dirs,
            env,
            credentials,
            credentials_dir,
            notify_path,
            listen,
            accept,
            pre,
            start,
            post,
            waited,
            forking,
            conditions,
            argv,
            sync: false,
        })
    }

    /// Every command of the unit, in the order they run.
    pub fn commands(&self) -> impl Iterator<Item = &Command> {
        self.pre.iter().chain(&self.start).chain(&self.post)
    }
}

/// Topological order by After=. Ties keep the order of the facts file.
pub fn order_services(mut services: Vec<Service>) -> Result<Vec<Service>, String> {
    fn visit<'a>(
        index: usize,
        services: &'a [Service],
        by_name: &HashMap<&str, usize>,
        trail: &mut Vec<&'a str>,
        done: &mut HashSet<&'a str>,
        order: &mut Vec<usize>,
    ) -> Result<(), String> {
        let service = &services[index];
        let name = service.name.as_str();
        if done.contains(name) {
            return Ok(());
        }
        if trail.contains(&name) {
            return Err(format!("ordering cycle through {name}"));
        }
        trail.push(name);
        for dep in &service.after {
            let Some(&dep) = by_name.get(dep.as_str()) else {
                return Err(format!("{name} is ordered after {dep}, which is not a unit of the appliance"));
            };
            visit(dep, services, by_name, trail, done, order)?;
        }
        trail.pop();
        done.insert(name);
        order.push(index);
        Ok(())
    }

    let by_name: HashMap<&str, usize> = services.iter().enumerate().map(|(index, s)| (s.name.as_str(), index)).collect();
    let mut done = HashSet::new();
    let mut order = Vec::new();
    for index in 0..services.len() {
        visit(index, &services, &by_name, &mut Vec::new(), &mut done, &mut order)?;
    }
    // A unit with dependents is waited for before they start.
    let waited_for: HashSet<String> = services.iter().flat_map(|s| s.after.iter().cloned()).collect();
    for service in &mut services {
        service.sync = waited_for.contains(&service.name);
    }
    let mut slots: Vec<Option<Service>> = services.into_iter().map(Some).collect();
    Ok(order.into_iter().map(|index| slots[index].take().expect("each unit is ordered once")).collect())
}
