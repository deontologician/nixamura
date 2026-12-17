// SPDX-License-Identifier: GPL-2.0
//! initramfs.list and /etc: the image's root filesystem.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::json::Json;
use super::py;
use super::unit::{Credential, Service, NOTIFY_DIR};

/// A map that remembers the order its keys first arrived in, like a Python
/// dict: /etc/passwd and /etc/group list equal ids in that order.
struct Ordered<V>(Vec<(String, V)>);

impl<V> Ordered<V> {
    fn set(&mut self, key: &str, value: V) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(pair) => pair.1 = value,
            None => self.0.push((key.to_string(), value)),
        }
    }
}

/// Write the /etc files generated from the facts into `outdir`/etc and
/// return their names, sorted.
pub fn emit_etc(facts: &Json, services: &[Service], outdir: &str) -> Result<Vec<String>, String> {
    // name -> (uid, gid, home, shell)
    let mut users = Ordered(vec![("root".to_string(), (0, 0, "/root".to_string(), "/bin/sh".to_string()))]);
    let mut groups = Ordered(vec![("root".to_string(), 0)]);
    let mut members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Every declared account, then the services' own (which also cover
    // DynamicUser= names that NixOS does not declare).
    let accounts = facts.get("accounts");
    for account in accounts.and_then(|a| a.get("users")).map(Json::items).unwrap_or_default() {
        let entry = (
            account.int_at("uid")?,
            account.int_at("gid")?,
            py::to_str(account.at("home")?),
            py::to_str(account.at("shell")?),
        );
        users.set(&py::to_str(account.at("name")?), entry);
    }
    for group in accounts.and_then(|a| a.get("groups")).map(Json::items).unwrap_or_default() {
        let name = py::to_str(group.at("name")?);
        groups.set(&name, group.int_at("gid")?);
        let listed = group.at("members")?.items();
        if !listed.is_empty() {
            members.entry(name).or_default().extend(listed.iter().map(py::to_str));
        }
    }
    for svc in services {
        users.set(&svc.user.name, (svc.uid, svc.gid, svc.user.home.clone(), svc.user.shell.clone()));
        groups.set(&svc.user.group, svc.gid);
        for extra in &svc.groups {
            groups.set(&extra.name, extra.gid);
            members.entry(extra.name.clone()).or_default().insert(svc.user.name.clone());
        }
    }
    // Stable sorts: accounts that share an id stay in the order they arrived.
    users.0.sort_by_key(|(_, (uid, ..))| *uid);
    groups.0.sort_by_key(|(_, gid)| *gid);
    let passwd: String = users
        .0
        .iter()
        .map(|(name, (uid, gid, home, shell))| format!("{name}:x:{uid}:{gid}::{home}:{shell}\n"))
        .collect();
    let group: String = groups
        .0
        .iter()
        .map(|(name, gid)| {
            let listed: Vec<&str> = members.get(name).into_iter().flatten().map(String::as_str).collect();
            format!("{name}:x:{gid}:{}\n", listed.join(","))
        })
        .collect();
    let host = py::to_str(facts.at("hostName")?);
    let files = BTreeMap::from([
        ("passwd", passwd),
        ("group", group),
        ("hosts", format!("127.0.0.1 localhost\n::1 localhost\n127.0.0.2 {host}\n")),
        // Names resolve from the files above only; there is no resolver.
        ("nsswitch.conf", "passwd: files\ngroup: files\nhosts: files\n".to_string()),
        ("hostname", format!("{host}\n")),
    ]);
    let etc = format!("{outdir}/etc");
    fs::create_dir_all(&etc).map_err(|error| format!("{etc}: {error}"))?;
    for (name, content) in &files {
        let path = format!("{etc}/{name}");
        fs::write(&path, content).map_err(|error| format!("{path}: {error}"))?;
    }
    Ok(files.keys().map(|name| name.to_string()).collect())
}

const BASE_DIR_MODES: [(&str, u32); 15] = [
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
    ("/var/tmp", 0o1777),
    ("/nix", 0o755),
    ("/nix/store", 0o755),
];

/// What the image holds, for the manifest.
#[derive(Default)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
}

/// The list being written, and the directories it already has.
struct Listing {
    lines: Vec<String>,
    stats: Stats,
    made: HashSet<String>,
}

impl Listing {
    fn comment(&mut self, text: &str) {
        self.lines.push(format!("# {text}"));
    }

    fn entry(&mut self, fields: &[&str]) -> Result<(), String> {
        if fields.iter().any(|field| field.contains(['\t', '\n'])) {
            return Err(format!(
                "file name with a tab or newline cannot go in the image: {}",
                py::repr(fields[1])
            ));
        }
        self.lines.push(fields.join("\t"));
        Ok(())
    }

    fn dir(&mut self, path: &str, mode: u32, uid: i64, gid: i64) -> Result<(), String> {
        self.stats.dirs += 1;
        self.entry(&["dir", path, &format!("{mode:o}"), &uid.to_string(), &gid.to_string()])
    }

    fn slink(&mut self, path: &str, target: &str) -> Result<(), String> {
        self.stats.symlinks += 1;
        self.entry(&["slink", path, target, "777", "0", "0"])
    }

    fn file(&mut self, path: &str, source: &str, mode: &str, uid: i64, gid: i64) -> Result<(), String> {
        self.stats.files += 1;
        self.entry(&["file", path, source, mode, &uid.to_string(), &gid.to_string()])
    }

    /// Whether `path` still has to be listed: true once, for a directory
    /// that is neither listed yet nor part of the base tree.
    fn wanted(&mut self, path: &str) -> bool {
        !BASE_DIR_MODES.iter().any(|(base, _)| *base == path) && self.made.insert(path.to_string())
    }

    /// List the directories above the last component of `parts`, root-owned.
    fn parents(&mut self, parts: &[&str]) -> Result<(), String> {
        for depth in 1..parts.len() {
            let parent = format!("/{}", parts[..depth].join("/"));
            if self.wanted(&parent) {
                self.dir(&parent, 0o755, 0, 0)?;
            }
        }
        Ok(())
    }

    /// One store path: a file, a symlink, or a tree.
    fn store_path(&mut self, root: &str) -> Result<(), String> {
        let info = fs::symlink_metadata(root).map_err(|error| format!("{root}: {error}"))?;
        if info.is_symlink() {
            self.slink(root, &read_link(root)?)
        } else if info.is_dir() {
            self.tree(root)
        } else {
            self.stats.bytes += info.len();
            self.file(root, root, &format!("{:o}", info.permissions().mode() & 0o7777), 0, 0)
        }
    }

    /// A directory and everything below it: the directory itself, then its
    /// files and symlinks by name, then its subdirectories by name.
    fn tree(&mut self, dirpath: &str) -> Result<(), String> {
        let unreadable = |error| format!("{dirpath}: {error}");
        let mode = fs::symlink_metadata(dirpath).map_err(unreadable)?.permissions().mode() & 0o7777;
        self.dir(dirpath, mode, 0, 0)?;

        let mut plain = Vec::new();
        // Symlinks to directories come after everything else: the order the
        // Python generator produced, which the image's inode numbers follow.
        let mut dir_links = Vec::new();
        let mut subdirs = Vec::new();
        for entry in fs::read_dir(dirpath).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| format!("file name in {dirpath} is not UTF-8: {name:?}"))?;
            let path = if dirpath.ends_with('/') { format!("{dirpath}{name}") } else { format!("{dirpath}/{name}") };
            let info = fs::symlink_metadata(&path).map_err(|error| format!("{path}: {error}"))?;
            if info.is_dir() {
                subdirs.push(path);
            } else if info.is_symlink() && fs::metadata(&path).is_ok_and(|target| target.is_dir()) {
                dir_links.push((path, info));
            } else {
                plain.push((path, info));
            }
        }
        // Siblings share the directory prefix, so sorting paths sorts names.
        plain.sort_by(|a, b| a.0.cmp(&b.0));
        dir_links.sort_by(|a, b| a.0.cmp(&b.0));
        subdirs.sort();
        for (path, info) in plain.iter().chain(&dir_links) {
            if info.is_symlink() {
                self.slink(path, &read_link(path)?)?;
            } else if info.is_file() {
                self.stats.bytes += info.len();
                self.file(path, path, &format!("{:o}", info.permissions().mode() & 0o7777), 0, 0)?;
            } else {
                return Err(format!("unsupported file type in closure: {path}"));
            }
        }
        for path in &subdirs {
            self.tree(path)?;
        }
        Ok(())
    }
}

fn read_link(path: &str) -> Result<String, String> {
    fs::read_link(path)
        .map_err(|error| format!("{path}: {error}"))?
        .into_os_string()
        .into_string()
        .map_err(|target| format!("target of symlink {path} is not UTF-8: {target:?}"))
}

/// The root filesystem as a list for `nixamura mkcpio`, and what it holds.
/// Literal credentials are written under `outdir`/credentials on the way.
pub fn emit_initramfs_list(
    services: &[Service],
    store_paths: &[String],
    etc_files: &[String],
    outdir: &str,
    links: Option<&Json>,
    directories: &[Json],
    volumes: &[Json],
) -> Result<(String, Stats), String> {
    let mut list = Listing {
        lines: vec!["# GENERATED by nixamura: the root filesystem. Tab-separated; `nixamura mkcpio` packs it.".to_string()],
        stats: Stats::default(),
        made: HashSet::new(),
    };

    for (path, mode) in BASE_DIR_MODES {
        list.dir(path, mode, 0, 0)?;
    }

    list.comment("as on NixOS, where systemd-tmpfiles makes this link at boot");
    list.slink("/var/run", "../run")?;
    list.comment("console for PID 1 before devtmpfs is mounted");
    list.entry(&["nod", "/dev/console", "600", "0", "0", "c", "5", "1"])?;

    list.comment("service directories (RuntimeDirectory=, LogsDirectory=, ...)");
    if services.iter().any(|svc| svc.kind == "notify") {
        list.dir(NOTIFY_DIR, 0o755, 0, 0)?;
    }
    for svc in services {
        for (path, mode) in &svc.dirs {
            if !list.made.insert(path.clone()) {
                continue;
            }
            match mode {
                None => list.dir(path, 0o755, 0, 0)?,
                Some(mode) => list.dir(path, *mode, svc.uid, svc.gid)?,
            }
        }
    }

    list.comment("systemd.tmpfiles directories owned by the services' users");
    // Parents before children, whatever order the rules came in: a parent
    // listed implicitly, for a child, would be root's.
    let mut directories: Vec<&Json> = directories.iter().collect();
    directories.sort_by_cached_key(|item| item.at("path").map(py::to_str).unwrap_or_default());
    for item in directories {
        let path = py::to_str(item.at("path")?);
        let parts: Vec<&str> = path.trim_end_matches('/').trim_matches('/').split('/').collect();
        list.parents(&parts)?;
        let path = format!("/{}", parts.join("/"));
        if list.wanted(&path) {
            let mode = py::octal(&py::to_str(item.at("mode")?))?;
            list.dir(&path, mode, item.int_at("uid")?, item.int_at("gid")?)?;
        }
    }

    list.comment("directories the configuration's disks are mounted on");
    for volume in volumes {
        let path = py::to_str(volume.at("mountPoint")?);
        let parts: Vec<&str> = path.trim_end_matches('/').trim_matches('/').split('/').collect();
        list.parents(&parts)?;
        let path = format!("/{}", parts.join("/"));
        if list.wanted(&path) {
            list.dir(&path, 0o755, 0, 0)?;
        }
    }

    for svc in services.iter().filter(|svc| !svc.credentials.is_empty()) {
        if list.made.insert("/run/credentials".to_string()) {
            list.dir("/run/credentials", 0o755, 0, 0)?;
        }
        if list.made.insert(svc.credentials_dir.clone()) {
            list.dir(&svc.credentials_dir, 0o500, svc.uid, svc.gid)?;
        }
        let literals = format!("{outdir}/credentials/{}", svc.ident);
        fs::create_dir_all(&literals).map_err(|error| format!("{literals}: {error}"))?;
        for credential in &svc.credentials {
            let (name, source) = match credential {
                Credential::File { name, source } => (name, source.clone()),
                Credential::Literal { name, content } => {
                    let source = format!("{literals}/{name}");
                    fs::write(&source, content).map_err(|error| format!("{source}: {error}"))?;
                    (name, source)
                }
            };
            list.file(&format!("{}/{name}", svc.credentials_dir), &source, "400", svc.uid, svc.gid)?;
        }
    }

    list.comment("paths NixOS provides to every program");
    let mut links: Vec<&(String, Json)> = links.map(Json::pairs).unwrap_or_default().iter().collect();
    links.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, target) in links {
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        list.parents(&parts)?;
        list.slink(path, &py::to_str(target))?;
    }

    list.comment("generated from the facts");
    for name in etc_files {
        list.file(&format!("/etc/{name}"), &format!("{outdir}/etc/{name}"), "644", 0, 0)?;
    }

    let mut roots: Vec<&String> = store_paths.iter().collect();
    roots.sort();
    for root in roots {
        list.comment(root);
        list.store_path(root)?;
    }
    Ok((list.lines.join("\n") + "\n", list.stats))
}
