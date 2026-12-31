// SPDX-License-Identifier: GPL-2.0
//! The generator's inputs as nix/facts.nix and `nixamura analyze` write
//! them. A field the generator does not read is not listed here.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde_json::Value;

pub const SCHEMA: &str = "nixamura.closure/v2";

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Facts {
    pub host_name: String,
    pub platform: String,
    pub cpus: Option<u32>,
    #[serde(default)]
    pub ring0: bool,
    #[serde(default)]
    pub kernel_params: Vec<String>,
    pub network: Network,
    pub firewall: Option<Firewall>,
    #[serde(default)]
    pub volumes: Vec<Volume>,
    pub services: Vec<ServiceFact>,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    /// Paths every program may assume, as symlinks into the store.
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    #[serde(default)]
    pub accounts: Accounts,
    #[serde(default)]
    pub directories: Vec<Directory>,
    #[serde(default)]
    pub allocated_ids: Vec<String>,
    pub assumptions: Vec<Assumption>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    pub interface: Interface,
    pub default_gateway: String,
    #[serde(default)]
    pub ipv6: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Interface {
    pub name: String,
    pub address: String,
    pub prefix_length: u32,
}

/// networking.firewall, when it is on.
#[derive(Deserialize)]
pub struct Firewall {
    pub trusted: Vec<String>,
    pub ping: bool,
    pub ports: Ports,
    pub interfaces: BTreeMap<String, Ports>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ports {
    pub tcp: Vec<u16>,
    pub udp: Vec<u16>,
    pub tcp_ranges: Vec<(u16, u16)>,
    pub udp_ranges: Vec<(u16, u16)>,
}

/// A disk of the configuration; `flags` are the kernel's names.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    pub mount_point: String,
    pub device: String,
    pub fs_type: String,
    pub flags: Vec<String>,
}

#[derive(Deserialize, Default)]
pub struct Accounts {
    pub users: Vec<Account>,
    pub groups: Vec<Group>,
}

#[derive(Deserialize)]
pub struct Account {
    pub name: String,
    pub uid: i64,
    pub gid: i64,
    pub home: String,
    pub shell: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Group {
    pub name: String,
    pub gid: i64,
    #[serde(default)]
    pub members: Vec<String>,
}

/// What a systemd-tmpfiles rule makes: a directory, or with `target` a
/// link to it.
#[derive(Deserialize)]
pub struct Directory {
    pub path: String,
    pub mode: String,
    pub uid: i64,
    pub gid: i64,
    #[serde(default)]
    pub target: Option<String>,
}

/// An assumption the configuration acknowledged, for the manifest.
#[derive(Deserialize)]
pub struct Assumption {
    pub id: String,
    pub statement: String,
    pub source: String,
    pub guard: String,
}

/// One unit as NixOS configured it; `unit::Service` is what it resolves to.
#[derive(Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServiceFact {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Absent for an account NixOS gives no id.
    pub uid: Option<i64>,
    pub gid: Option<i64>,
    #[serde(default)]
    pub groups: Vec<Group>,
    pub user: User,
    pub service_config: BTreeMap<String, Setting>,
    #[serde(default)]
    pub stop: Stop,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub explicit_user: bool,
    /// What the unit's socket unit listens on.
    #[serde(default)]
    pub listen: Vec<ListenFact>,
    #[serde(default)]
    pub accept: bool,
    #[serde(default)]
    pub conditions: BTreeMap<String, Setting>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
}

/// The account a service runs as.
#[derive(Deserialize, Default, Clone, Debug)]
pub struct User {
    pub name: String,
    pub group: String,
    pub home: String,
    pub shell: String,
}

/// KillSignal= and TimeoutStopSec=, where the unit sets them.
#[derive(Deserialize, Default, Clone)]
pub struct Stop {
    pub signal: Option<String>,
    pub timeout: Option<Setting>,
}

#[derive(Deserialize, Clone)]
pub struct ListenFact {
    #[serde(rename = "type")]
    pub kind: String,
    pub address: String,
}

/// The value of a unit setting: NixOS allows text, a number, a flag, or a
/// list of them.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum Setting {
    Null,
    Flag(bool),
    Int(i64),
    Float(f64),
    Text(String),
    List(Vec<Setting>),
}

impl Setting {
    /// One value or a list of them, as a list.
    pub fn list(self) -> Vec<Setting> {
        match self {
            Setting::Null => Vec::new(),
            Setting::List(items) => items,
            single => vec![single],
        }
    }

    /// Whether the setting says nothing: no value, no text, no items.
    pub fn is_empty(&self) -> bool {
        match self {
            Setting::Null => true,
            Setting::Text(text) => text.is_empty(),
            Setting::List(items) => items.is_empty(),
            _ => false,
        }
    }

    /// A boolean, in any of systemd's spellings.
    pub fn flag(&self) -> Result<bool, String> {
        match self.to_string().as_str() {
            "1" | "yes" | "true" | "on" => Ok(true),
            "0" | "no" | "false" | "off" => Ok(false),
            other => Err(format!("{other:?} is not a boolean")),
        }
    }

    pub fn int(&self) -> Result<i64, String> {
        let text = self.to_string();
        text.trim().parse().map_err(|_| format!("{text:?} is not an integer"))
    }
}

/// As the unit file would spell it; the items of a list on one line.
impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Setting::Null => Ok(()),
            Setting::Flag(flag) => write!(f, "{flag}"),
            Setting::Int(number) => write!(f, "{number}"),
            Setting::Float(number) => write!(f, "{number}"),
            Setting::Text(text) => f.write_str(text),
            Setting::List(items) => {
                let items: Vec<String> = items.iter().map(Setting::to_string).collect();
                f.write_str(&items.join(" "))
            }
        }
    }
}

/// The call-site analysis of the closure's programs.
#[derive(Deserialize)]
pub struct Syscalls {
    /// Some call site takes its number from run-time input.
    pub open: bool,
    pub numbers: Vec<u32>,
    pub names: Vec<String>,
    pub dynamic: Vec<Value>,
    pub stats: BTreeMap<String, Value>,
}
