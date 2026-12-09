//! The socket intake: one unix socket, every connecting peer routed to its
//! store by its identity: the systemd unit it runs in, or the LXC container.
//!
//! The access list is `/etc/timberfs/socket.d/<kind>/<name>.conf`, one
//! subdirectory per kind of identity (`unit/`, `lxc/`): a peer with no file
//! is refused. Shared defaults live in `/etc/timberfs/socket.conf`.
//!
//! See issues #216 and #221 for the design.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use crate::writer::{Declarations, Options, Writer};

pub const DEFAULTS_FILE: &str = "socket.conf";
pub const CONF_DIR: &str = "socket.d";
/// Grants keyed by the peer's systemd unit.
pub const UNIT_DIR: &str = "unit";
/// Grants keyed by the peer's LXC container.
pub const LXC_DIR: &str = "lxc";

/// liblxc's name for the cgroup a container's processes run in, followed
/// by the container's name.
const LXC_PAYLOAD: &str = "lxc.payload.";

const STORE: &str = "STORE";
const FOREST: &str = "FOREST";
const STORE_PATH: &str = "STORE_PATH";
const SELECT: &str = "SELECT";
const DECLARE: &str = "DECLARE";
const FALLBACK: &str = "FALLBACK";

const GRANT_KEYS: &[&str] = &[STORE, FOREST, STORE_PATH, SELECT, DECLARE];
const PREAMBLE_KEYS: &[&str] = &[STORE, FOREST, STORE_PATH, SELECT, DECLARE, FALLBACK];
const DEFAULT_KEYS: &[&str] = &[FOREST, DECLARE];

/// A channel name travels in a stream-start field and in an fd name, so it
/// is kept to characters neither gives a meaning.
const CHANNEL_MAX: usize = 64;

const DEFAULT_FOREST: &str = "default";

/// The unit types systemd knows; a name with any other suffix is not a unit.
const UNIT_TYPES: &[&str] = &[
    "service",
    "socket",
    "target",
    "device",
    "mount",
    "automount",
    "swap",
    "timer",
    "path",
    "slice",
    "scope",
];

const UNIT_NAME_MAX: usize = 255;
/// A file name's 255 bytes, less the grant file's `.conf`.
const LXC_NAME_MAX: usize = 255 - ".conf".len();

/// A systemd unit name, checked against systemd's own rules so it is safe
/// to build a file name from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    prefix: String,
    /// The escaped instance of a template instance (`bar` in
    /// `foo@bar.service`); empty for a template, None for a plain unit.
    instance: Option<String>,
    suffix: String,
}

impl Unit {
    pub fn parse(name: &str) -> anyhow::Result<Unit> {
        if name.is_empty() || name.len() > UNIT_NAME_MAX {
            bail!("{name:?} is not a unit name: it must be 1 to {UNIT_NAME_MAX} bytes");
        }
        if let Some(bad) = name.chars().find(|c| {
            !(c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.' | '\\' | '@'))
        }) {
            bail!("{name:?} is not a unit name: {bad:?} is not allowed in one");
        }
        let Some((stem, suffix)) = name.rsplit_once('.') else {
            bail!("{name:?} is not a unit name: it has no type suffix");
        };
        if !UNIT_TYPES.contains(&suffix) {
            bail!("{name:?} is not a unit name: .{suffix} is not a unit type");
        }
        let (prefix, instance) = match stem.split_once('@') {
            None => (stem, None),
            Some((p, i)) => {
                if i.contains('@') {
                    bail!("{name:?} is not a unit name: it has more than one '@'");
                }
                (p, Some(i))
            }
        };
        if prefix.is_empty() {
            bail!("{name:?} is not a unit name: the part before the suffix is empty");
        }
        Ok(Unit {
            name: name.to_string(),
            prefix: prefix.to_string(),
            instance: instance.map(str::to_string),
            suffix: suffix.to_string(),
        })
    }

    pub fn is_template(&self) -> bool {
        self.instance.as_deref() == Some("")
    }

    pub fn instance(&self) -> Option<&str> {
        self.instance.as_deref().filter(|i| !i.is_empty())
    }

    /// `foo@.service` for `foo@bar.service`.
    pub fn template(&self) -> Option<String> {
        self.instance()
            .map(|_| format!("{}@.{}", self.prefix, self.suffix))
    }

    /// The unit name without its type suffix: the default store name.
    pub fn stem(&self) -> String {
        match &self.instance {
            None => self.prefix.clone(),
            Some(i) => format!("{}@{i}", self.prefix),
        }
    }
}

/// Who is at the other end of a connection: what its grant is keyed by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peer {
    Unit(Unit),
    /// An LXC container, by liblxc's name for it.
    Lxc(String),
}

impl From<Unit> for Peer {
    fn from(unit: Unit) -> Peer {
        Peer::Unit(unit)
    }
}

impl Peer {
    /// A container name names its grant file and its default store, so it
    /// holds no '/' and does not start with '.'.
    pub fn lxc(name: &str) -> anyhow::Result<Peer> {
        if name.is_empty() || name.len() > LXC_NAME_MAX {
            bail!("{name:?} is not a container name: it must be 1 to {LXC_NAME_MAX} bytes");
        }
        if name.starts_with('.') {
            bail!("{name:?} is not a container name: it starts with '.'");
        }
        if let Some(bad) = name
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        {
            bail!("{name:?} is not a container name: {bad:?} is not allowed in one");
        }
        Ok(Peer::Lxc(name.to_string()))
    }

    /// The inverse of [`Peer::id`].
    pub fn parse(id: &str) -> anyhow::Result<Peer> {
        match id.strip_prefix("lxc:") {
            Some(name) => Peer::lxc(name),
            None => Unit::parse(id).map(Peer::Unit),
        }
    }

    /// The unit's name, or `lxc:<name>`: how the peer is named in messages
    /// and in the manifest of the store it writes.
    pub fn id(&self) -> String {
        match self {
            Peer::Unit(u) => u.name.clone(),
            Peer::Lxc(name) => format!("lxc:{name}"),
        }
    }

    /// The default store name.
    fn stem(&self) -> String {
        match self {
            Peer::Unit(u) => u.stem(),
            Peer::Lxc(name) => name.clone(),
        }
    }

    /// What `%i` expands to.
    fn instance(&self) -> Option<&str> {
        match self {
            Peer::Unit(u) => u.instance(),
            Peer::Lxc(_) => None,
        }
    }

    /// The peer's own grant file.
    pub fn grant_file(&self, etc: &Path) -> PathBuf {
        let dir = etc.join(CONF_DIR);
        match self {
            Peer::Unit(u) => dir.join(UNIT_DIR).join(format!("{}.conf", u.name)),
            Peer::Lxc(name) => dir.join(LXC_DIR).join(format!("{name}.conf")),
        }
    }
}

impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.id())
    }
}

/// The peer a process is, from the text of `/proc/<pid>/cgroup`.
///
/// It is read from the first segment below the slices, as systemd's
/// `cg_path_get_unit` reads a unit, never the last path component: a unit
/// with delegation can create child cgroups of any name, including another
/// unit's or a container's. That segment is a container's when it is
/// liblxc's payload cgroup, and must otherwise be a unit.
pub fn peer_of_cgroup(text: &str) -> Option<Peer> {
    let mut unified = None;
    let mut named = None;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if id == "0" && controllers.is_empty() {
            unified = Some(path);
        } else if controllers == "name=systemd" {
            named = Some(path);
        }
    }
    // On a hybrid host both are present and agree; the named hierarchy is
    // the one systemd keeps on a v1-only host.
    peer_of_cgroup_path(named.or(unified)?)
}

fn peer_of_cgroup_path(path: &str) -> Option<Peer> {
    let first = path
        .split('/')
        .filter(|c| !c.is_empty())
        // A container may be named `foo.slice`.
        .find(|c| c.starts_with(LXC_PAYLOAD) || !c.ends_with(".slice"))?;
    // Before the unit parse: `lxc.payload.service` is a valid unit name.
    if let Some(name) = first.strip_prefix(LXC_PAYLOAD) {
        return Peer::lxc(name).ok();
    }
    // cgroup v1 escapes a name that could collide with a kernel file by
    // prefixing '_'.
    let name = first.strip_prefix('_').unwrap_or(first);
    let unit = Unit::parse(name).ok()?;
    if unit.is_template() || unit.suffix == "slice" {
        return None;
    }
    Some(Peer::Unit(unit))
}

/// What `socket.conf` declares for every grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Defaults {
    forest: Option<String>,
    declare: Option<Vec<String>>,
}

/// Where a grant's store is, before `%i` is expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Locate {
    /// `<forest dir>/<store>/<store>.log`. A None store is the unit's stem.
    Named {
        forest: String,
        store: Option<String>,
    },
    Path(String),
    /// The one existing store in the forest that the selector matches.
    Select {
        forest: String,
        selector: String,
    },
}

/// The store one channel of a peer writes: a section of its file, or the
/// preamble, merged with what it inherits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub locate: Locate,
    pub declare: Vec<String>,
    /// The section this came from; None for the preamble.
    pub channel: Option<String>,
}

/// One peer's grant file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantFile {
    /// What a connection naming no channel writes.
    pub main: Grant,
    pub channels: BTreeMap<String, Grant>,
    /// The section a channel the file does not list writes to.
    pub fallback: Option<String>,
}

impl GrantFile {
    /// The grant for a connection on `channel`. None when the file neither
    /// lists it nor names a fallback.
    pub fn channel(&self, channel: Option<&str>) -> Option<&Grant> {
        let Some(name) = channel else {
            return Some(&self.main);
        };
        self.channels
            .get(name)
            .or_else(|| self.channels.get(self.fallback.as_deref()?))
    }
}

pub fn check_channel(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > CHANNEL_MAX {
        bail!("channel {name:?}: a channel name is 1 to {CHANNEL_MAX} characters");
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
    {
        bail!("channel {name:?}: {bad:?} is not allowed — only letters, digits, '-' and '_'");
    }
    Ok(())
}

type Lines<'a> = Vec<(usize, &'a str)>;

/// The preamble's lines, then each `[section]`'s, all numbered. Blank and
/// comment lines are dropped.
#[allow(clippy::type_complexity)]
fn split_sections(text: &str) -> anyhow::Result<(Lines<'_>, Vec<(String, usize, Lines<'_>)>)> {
    let mut preamble = Vec::new();
    let mut sections: Vec<(String, usize, Lines)> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let s = raw.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some(head) = s.strip_prefix('[') {
            let Some(name) = head.strip_suffix(']') else {
                bail!("line {line}: a section header ends with ']' — got {s:?}");
            };
            let name = name.trim();
            check_channel(name).with_context(|| format!("line {line}"))?;
            if let Some((_, first, _)) = sections.iter().find(|(n, _, _)| n == name) {
                bail!("line {line}: [{name}] was already declared on line {first}");
            }
            sections.push((name.to_string(), line, Vec::new()));
            continue;
        }
        match sections.last_mut() {
            Some((_, _, lines)) => lines.push((line, s)),
            None => preamble.push((line, s)),
        }
    }
    Ok((preamble, sections))
}

/// The key/value lines, with their line numbers. Keys outside `allowed`
/// and repeated keys are errors.
fn key_values<'a>(
    lines: &[(usize, &'a str)],
    allowed: &[&str],
) -> anyhow::Result<Vec<(usize, &'a str, &'a str)>> {
    let mut out: Vec<(usize, &str, &str)> = Vec::new();
    for &(line, s) in lines {
        let Some((key, value)) = s.split_once('=') else {
            bail!("line {line}: expected KEY=VALUE — got {s:?}");
        };
        let (key, value) = (key.trim(), value.trim());
        if !allowed.contains(&key) {
            if key == FALLBACK {
                bail!("line {line}: {FALLBACK} belongs in a grant file's preamble, before its first section");
            }
            if GRANT_KEYS.contains(&key) {
                bail!(
                    "line {line}: {key} names one peer's store, so it belongs in that peer's grant file"
                );
            }
            bail!(
                "line {line}: unknown key {key:?} — this file reads {}",
                allowed.join(", ")
            );
        }
        if let Some((first, _, _)) = out.iter().find(|(_, k, _)| *k == key) {
            bail!("line {line}: {key} was already set on line {first}");
        }
        out.push((line, key, value));
    }
    Ok(out)
}

fn declarations(value: &str, line: usize) -> anyhow::Result<Vec<String>> {
    value
        .split_whitespace()
        .map(|w| match w.split_once('=') {
            Some((k, _)) if !k.is_empty() => Ok(w.to_string()),
            _ => bail!("line {line}: {DECLARE} takes KEY=VALUE words — got {w:?}"),
        })
        .collect()
}

/// A specifier other than `%i` and `%%` is refused when the file is read,
/// so a typo is a startup error and not a refused peer later.
fn check_specifiers(value: &str, templated: bool, line: usize) -> anyhow::Result<()> {
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            continue;
        }
        match chars.next() {
            Some('%') => {}
            Some('i') if templated => {}
            Some('i') => bail!(
                "line {line}: %i is a unit's instance, and only a unit file for a template \
                 or an instance (a name with '@') has one"
            ),
            Some(other) => {
                bail!("line {line}: %{other} is not a specifier this file expands — only %i and %%")
            }
            None => bail!("line {line}: a trailing '%' — write %% for a literal one"),
        }
    }
    Ok(())
}

pub fn parse_defaults(text: &str) -> anyhow::Result<Defaults> {
    let (lines, sections) = split_sections(text)?;
    if let Some((name, line, _)) = sections.first() {
        bail!("line {line}: [{name}] — sections belong in a grant file");
    }
    let mut d = Defaults::default();
    for (line, key, value) in key_values(&lines, DEFAULT_KEYS)? {
        match key {
            FOREST => d.forest = Some(forest_name(value, line)?),
            _ => d.declare = Some(declarations(value, line)?),
        }
    }
    Ok(d)
}

fn forest_name(value: &str, line: usize) -> anyhow::Result<String> {
    if value.is_empty() {
        bail!("line {line}: {FOREST}= names no forest");
    }
    Ok(value.to_string())
}

/// Parse a unit's grant file. `templated` says the file is named for a
/// template or an instance, which is what makes `%i` meaningful in it.
///
/// A section inherits FOREST and DECLARE from the preamble, which inherits
/// them from `defaults`; where its store is, it says itself.
pub fn parse_grant(text: &str, templated: bool, defaults: &Defaults) -> anyhow::Result<GrantFile> {
    let (preamble, sections) = split_sections(text)?;
    let kv = key_values(&preamble, PREAMBLE_KEYS)?;
    let fallback = kv
        .iter()
        .find(|(_, k, _)| *k == FALLBACK)
        .map(|(l, _, v)| (*l, v.to_string()));
    let own: Vec<_> = kv.into_iter().filter(|(_, k, _)| *k != FALLBACK).collect();
    let main = parse_block(&own, templated, defaults, None)?;
    let inherited = Defaults {
        forest: Some(match &main.locate {
            Locate::Named { forest, .. } | Locate::Select { forest, .. } => forest.clone(),
            Locate::Path(_) => defaults
                .forest
                .clone()
                .unwrap_or_else(|| DEFAULT_FOREST.to_string()),
        }),
        declare: Some(main.declare.clone()),
    };
    let mut channels = BTreeMap::new();
    for (name, _, lines) in &sections {
        let kv = key_values(lines, GRANT_KEYS)?;
        let grant = parse_block(&kv, templated, &inherited, Some(name))?;
        channels.insert(name.clone(), grant);
    }
    if let Some((line, name)) = &fallback {
        if !channels.contains_key(name) {
            bail!("line {line}: {FALLBACK}={name} names no section of this file");
        }
    }
    Ok(GrantFile {
        main,
        channels,
        fallback: fallback.map(|(_, n)| n),
    })
}

/// One block of a grant file: the preamble or a section.
fn parse_block(
    kv: &[(usize, &str, &str)],
    templated: bool,
    defaults: &Defaults,
    channel: Option<&str>,
) -> anyhow::Result<Grant> {
    let get = |k: &str| {
        kv.iter()
            .find(|(_, key, _)| *key == k)
            .map(|(l, _, v)| (*l, *v))
    };

    let store = get(STORE);
    let forest = get(FOREST);
    let path = get(STORE_PATH);
    let select = get(SELECT);
    let declare = get(DECLARE);

    if let Some((line, _)) = path {
        for (other, set) in [(STORE, store), (FOREST, forest), (SELECT, select)] {
            if set.is_some() {
                bail!("line {line}: {STORE_PATH} says where the store is, so {other} cannot also be set");
            }
        }
    }
    if let (Some((line, _)), Some(_)) = (select, store) {
        bail!("line {line}: {SELECT} finds the store by its labels, so {STORE} cannot also be set");
    }
    if let (Some(_), Some((line, _))) = (select, declare) {
        bail!("line {line}: {SELECT} never creates a store, so {DECLARE} has nothing to seed");
    }
    for (line, key, value) in kv {
        if matches!(*key, STORE | STORE_PATH | SELECT) {
            check_specifiers(value, templated, *line)?;
        }
    }

    let forest = match forest {
        Some((line, v)) => forest_name(v, line)?,
        None => defaults
            .forest
            .clone()
            .unwrap_or_else(|| DEFAULT_FOREST.to_string()),
    };
    let locate = if let Some((line, v)) = path {
        if !Path::new(v).is_absolute() {
            bail!("line {line}: {STORE_PATH}={v} must be an absolute path");
        }
        Locate::Path(v.to_string())
    } else if let Some((line, v)) = select {
        crate::select::Selector::parse(&v.replace("%i", "x"))
            .with_context(|| format!("line {line}: {SELECT}={v}"))?;
        Locate::Select {
            forest,
            selector: v.to_string(),
        }
    } else {
        if let Some((line, v)) = store {
            check_store_name(v).with_context(|| format!("line {line}"))?;
        }
        Locate::Named {
            forest,
            store: store.map(|(_, v)| v.to_string()),
        }
    };
    let declare = match declare {
        Some((line, v)) => declarations(v, line)?,
        None => defaults.declare.clone().unwrap_or_default(),
    };
    Ok(Grant {
        locate,
        declare,
        channel: channel.map(str::to_string),
    })
}

/// A store name becomes a directory and a handle, so it is validated, not
/// sanitized: it was written by whoever runs the machine.
fn check_store_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        bail!("an empty store name");
    }
    if name.starts_with('.') {
        bail!("store {name:?}: a leading dot hides the directory");
    }
    if let Some(bad) = name
        .chars()
        .find(|c| c.is_whitespace() || *c == '/' || *c == '\0')
    {
        bail!("store {name:?}: {bad:?} is not allowed in a store name");
    }
    Ok(())
}

/// Expand `%i` and `%%`. The instance is systemd's escaped form, which
/// never contains '/'.
fn expand(value: &str, peer: &Peer) -> anyhow::Result<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('i') => match peer.instance() {
                Some(i) => out.push_str(i),
                None => bail!("{peer} has no instance for %i"),
            },
            other => bail!(
                "unexpected specifier %{}",
                other.map(String::from).unwrap_or_default()
            ),
        }
    }
    Ok(out)
}

/// The grant file for `peer`: its own, else (for a unit) its template's.
/// None when neither exists, which refuses the peer.
pub fn find_grant(etc: &Path, peer: &Peer) -> anyhow::Result<Option<GrantFile>> {
    let defaults = load_defaults(etc)?;
    let mut candidates = vec![(peer.grant_file(etc), false)];
    if let Peer::Unit(unit) = peer {
        candidates[0].1 = unit.instance().is_some();
        if let Some(template) = unit.template() {
            let file = etc
                .join(CONF_DIR)
                .join(UNIT_DIR)
                .join(format!("{template}.conf"));
            candidates.push((file, true));
        }
    }
    for (file, templated) in candidates {
        match std::fs::read_to_string(&file) {
            Ok(text) => {
                return parse_grant(&text, templated, &defaults)
                    .with_context(|| format!("in {}", file.display()))
                    .map(Some);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        }
    }
    Ok(None)
}

pub fn load_defaults(etc: &Path) -> anyhow::Result<Defaults> {
    let file = etc.join(DEFAULTS_FILE);
    match std::fs::read_to_string(&file) {
        Ok(text) => parse_defaults(&text).with_context(|| format!("in {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Defaults::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// A grant resolved for one peer: the store it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub dir: PathBuf,
    pub name: String,
    pub declare: Vec<String>,
    /// Whether a missing store may be created. A selector has no location
    /// to create one at.
    pub may_create: bool,
}

impl Target {
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
}

/// Resolve `grant` for `peer`. `forest_dir` maps a forest name to its
/// directory.
pub fn resolve(
    grant: &Grant,
    peer: &Peer,
    forest_dir: impl Fn(&str) -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Target> {
    let target = |dir: PathBuf, name: String, may_create: bool| Target {
        dir,
        name,
        declare: grant.declare.clone(),
        may_create,
    };
    match &grant.locate {
        Locate::Named { forest, store } => {
            let store = match (store, &grant.channel) {
                (Some(s), _) => expand(s, peer)?,
                (None, None) => peer.stem(),
                (None, Some(channel)) => format!("{}-{channel}", peer.stem()),
            };
            check_store_name(&store)?;
            let dir = forest_dir(forest)?.join(&store);
            Ok(target(dir, format!("{store}.log"), true))
        }
        Locate::Path(p) => {
            let path = PathBuf::from(expand(p, peer)?);
            if path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            {
                bail!(
                    "{STORE_PATH} {} has a '.' or '..' component",
                    path.display()
                );
            }
            let (dir, name) = crate::query::resolve_backing(&path)?;
            check_store_name(&name)?;
            Ok(target(dir, name, true))
        }
        Locate::Select { forest, selector } => {
            let expr = expand(selector, peer)?;
            let sel = crate::select::Selector::parse(&expr)?;
            let dir = forest_dir(forest)?;
            let mut hits = crate::select::resolve(std::slice::from_ref(&dir), &sel);
            match hits.len() {
                1 => {
                    let m = hits.pop().unwrap();
                    Ok(target(m.dir, m.name, false))
                }
                0 => bail!("{SELECT}={expr} matches no store in forest {forest}"),
                n => {
                    let list = hits
                        .iter()
                        .map(|m| format!("  {}", m.dir.join(&m.name).display()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    bail!("{SELECT}={expr} matches {n} stores in forest {forest}:\n{list}")
                }
            }
        }
    }
}

/// What a store is created with: the host, then the grant's DECLARE.
fn store_declarations(host: &str, target: &Target) -> anyhow::Result<Declarations> {
    let mut d = Declarations::default();
    if !host.is_empty() {
        d.properties.insert("host".into(), host.to_string());
    }
    for word in &target.declare {
        let (k, v) = word.split_once('=').expect("checked when parsed");
        match k {
            "wal" => d.wal = v == "true",
            "index" => d.index = v == "true",
            "retain" => d.retain = Some(v.to_string()),
            "retain_size" => d.retain_size = Some(v.to_string()),
            _ => {
                d.properties.insert(k.to_string(), v.to_string());
            }
        }
    }
    Ok(d)
}

/// Every peer with a grant file under `etc`, and whether the file is a
/// template's (which names no one instance).
fn granted_peers(etc: &Path) -> anyhow::Result<Vec<(Peer, bool)>> {
    let mut peers = Vec::new();
    for dir in [UNIT_DIR, LXC_DIR] {
        let dir = etc.join(CONF_DIR).join(dir);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries {
            let file = entry?.file_name();
            let Some(id) = file.to_str().and_then(|f| f.strip_suffix(".conf")) else {
                continue;
            };
            let peer = if dir.ends_with(LXC_DIR) {
                Peer::lxc(id)
            } else {
                Unit::parse(id).map(Peer::Unit)
            };
            match peer {
                Ok(peer) => {
                    let template = matches!(&peer, Peer::Unit(u) if u.is_template());
                    peers.push((peer, template));
                }
                Err(e) => {
                    crate::warning!("timberfs: {}: ignored: {e:#}", dir.join(&file).display())
                }
            }
        }
    }
    peers.sort_by_key(|(p, _)| p.id());
    Ok(peers)
}

pub struct CreateOpts {
    pub etc: PathBuf,
    /// Peers by [`Peer::id`]; none means every peer with a grant file.
    pub peers: Vec<String>,
}

/// Create each store the grants declare that does not exist yet, as the
/// intake would on the peer's first connection, so its identity and
/// retention are in place before anything writes. An existing store is
/// left as it is.
pub fn cmd_socket_intake_create(opts: &CreateOpts) -> anyhow::Result<()> {
    let explicit = !opts.peers.is_empty();
    let peers = if explicit {
        opts.peers
            .iter()
            .map(|id| Peer::parse(id).map(|p| (p, false)))
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        granted_peers(&opts.etc)?
    };
    let host = crate::file_intake::hostname();
    let options = Options::default();
    let mut failed = 0usize;
    for (peer, template) in peers {
        if template {
            println!("{peer}: skipped, a template names no instance");
            continue;
        }
        let grant = match find_grant(&opts.etc, &peer) {
            Ok(Some(g)) => g,
            Ok(None) if explicit => {
                eprintln!(
                    "timberfs: {peer}: no grant file under {}",
                    opts.etc.display()
                );
                failed += 1;
                continue;
            }
            Ok(None) => continue,
            Err(e) => {
                eprintln!("timberfs: {peer}: {e:#}");
                failed += 1;
                continue;
            }
        };
        let grants = std::iter::once(&grant.main).chain(grant.channels.values());
        for g in grants {
            if let Err(e) = create_store(g, &peer, &host, &options) {
                eprintln!("timberfs: {peer}: {e:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} store(s) not created");
    }
    Ok(())
}

fn create_store(grant: &Grant, peer: &Peer, host: &str, options: &Options) -> anyhow::Result<()> {
    let target = resolve(grant, peer, crate::forest::dir_of)?;
    let path = target.path();
    if crate::format::rings_path(&target.dir, &target.name).exists() {
        println!("{peer}: {} exists", path.display());
        return Ok(());
    }
    if !target.may_create {
        bail!(
            "{} does not exist, and a selector never creates one",
            path.display()
        );
    }
    let writer =
        Writer::open(&path, options, &store_declarations(host, &target)?).map_err(|e| {
            crate::append::say(e.notices);
            anyhow::anyhow!("{}: {}", path.display(), e.reason)
        })?;
    claim(&target.dir, &target.name, &peer.id())?;
    crate::append::report_tick(&path.display().to_string(), writer.close());
    println!("{peer}: {} created", path.display());
    Ok(())
}

/// Entries a store's queue holds before the connections writing it stop
/// reading, so their peers' sockets fill: the backpressure a full FIFO
/// gives.
const LANE_DEPTH: usize = 1024;
const TICK: Duration = Duration::from_secs(1);
/// How often a connection looks up from its read to see whether the
/// process is stopping.
const POLL_MS: libc::c_int = 200;
/// An entry claiming more than this is refused rather than buffered.
const MAX_ENTRY: usize = 64 << 20;
/// How long a graceful stop waits for connections to save their state.
const DRAIN: Duration = Duration::from_secs(5);

/// The identity of the process at the other end of `stream`.
pub fn identify(stream: &UnixStream) -> anyhow::Result<Peer> {
    let fd = stream.as_raw_fd();
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("reading the peer's credentials");
    }
    let who = format!("pid {} uid {}", cred.pid, cred.uid);
    let pidfd = peer_pidfd(fd);
    let text = std::fs::read_to_string(format!("/proc/{}/cgroup", cred.pid))
        .with_context(|| format!("{who}: reading its cgroup (has it exited?)"))?;
    // The pid was recorded at connect. A live pidfd says the cgroup just
    // read is still that process's, not a later one's with the same pid.
    if let Some(pidfd) = pidfd {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                0,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                // Alive, but not ours to signal: another uid, when the
                // intake is not root. The kernel finds the process first.
                Some(libc::EPERM) => {}
                Some(libc::ESRCH) => bail!("{who}: exited before its cgroup could be read"),
                _ => bail!("{who}: could not confirm it is the process that connected: {e}"),
            }
        }
    }
    peer_of_cgroup(&text).with_context(|| format!("{who}: runs in no unit and no LXC container"))
}

/// The peer's pidfd, on a kernel that has `SO_PEERPIDFD` (6.5+).
fn peer_pidfd(fd: RawFd) -> Option<OwnedFd> {
    let mut pidfd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            &mut pidfd as *mut libc::c_int as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && pidfd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(pidfd) })
}

enum Msg {
    /// A record, with the write window it states or the time it arrived.
    Entry {
        first: u64,
        last: u64,
        data: Vec<u8>,
    },
    Close,
}

/// One open store: its writer runs on its own thread, so a slow store
/// holds up only the connections writing it.
struct Lane {
    /// The [`Peer::id`] writing it.
    peer: String,
    tx: SyncSender<Msg>,
    thread: thread::JoinHandle<()>,
}

pub type ForestDir = Box<dyn Fn(&str) -> anyhow::Result<PathBuf> + Send + Sync>;
pub type Identify = Box<dyn Fn(&UnixStream) -> anyhow::Result<Peer> + Send + Sync>;

pub struct Server {
    etc: PathBuf,
    options: Options,
    host: String,
    forest_dir: ForestDir,
    identify: Identify,
    lanes: Mutex<BTreeMap<PathBuf, Lane>>,
    /// What has been refused and said so, so a retrying peer is logged once.
    refused: Mutex<BTreeSet<String>>,
    /// Where a graceful stop leaves each connection's unparsed bytes.
    state: Option<PathBuf>,
    fdstore: Option<FdStore>,
    stopping: AtomicBool,
    active: AtomicUsize,
    next_conn: AtomicUsize,
    /// Tells this run's fd names from a previous run's.
    epoch: u64,
}

impl Server {
    pub fn new(etc: &Path, options: Options, forest_dir: ForestDir, identify: Identify) -> Server {
        Server {
            etc: etc.to_path_buf(),
            options,
            host: crate::file_intake::hostname(),
            forest_dir,
            identify,
            lanes: Mutex::new(BTreeMap::new()),
            refused: Mutex::new(BTreeSet::new()),
            state: None,
            fdstore: None,
            stopping: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            next_conn: AtomicUsize::new(0),
            epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
        }
    }

    /// Keep connections across a restart: each is handed to systemd's fd
    /// store, and a graceful stop leaves its unparsed bytes in `state`.
    pub fn keep_connections(mut self, fdstore: FdStore, state: &Path) -> Server {
        self.fdstore = Some(fdstore);
        self.state = Some(state.to_path_buf());
        self
    }

    /// Read one connection to its end, or until the process stops.
    /// `restored` is the fd-store name of a connection a previous run held.
    pub fn serve(&self, conn: UnixStream, restored: Option<String>) {
        self.active.fetch_add(1, Ordering::AcqRel);
        self.serve_counted(conn, restored);
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    fn serve_counted(&self, conn: UnixStream, restored: Option<String>) {
        let (named, mut channel) = restored
            .as_deref()
            .and_then(parse_fdname)
            .unwrap_or_default();
        let peer = match named.map_or_else(|| (self.identify)(&conn), Ok) {
            Ok(p) => p,
            Err(e) => {
                self.forget(restored.as_deref());
                self.refuse("unidentified", format!("refusing a peer: {e:#}"));
                return;
            }
        };
        let id = peer.id();
        let file = match find_grant(&self.etc, &peer) {
            Ok(Some(file)) => file,
            Ok(None) => {
                self.forget(restored.as_deref());
                self.refuse(
                    &id,
                    format!(
                        "refusing {id}: no grant — {} does not exist",
                        peer.grant_file(&self.etc).display()
                    ),
                );
                return;
            }
            Err(e) => {
                self.forget(restored.as_deref());
                self.refuse(&id, format!("refusing {id}: {e:#}"));
                return;
            }
        };

        let mut pending = Vec::new();
        if let Some(file) = restored.as_deref().and_then(|n| self.pending_file(n)) {
            if let Ok(saved) = std::fs::read(&file) {
                pending = saved;
            }
            let _ = std::fs::remove_file(&file);
        }

        let from_stream = match self.opening(&conn, &mut pending) {
            Ok(Opening::Channel(c)) => c,
            Ok(Opening::NotRecords) => {
                self.forget(restored.as_deref());
                self.refuse(
                    &id,
                    format!(
                        "refusing {id}: not a timberfs-records(5) stream, the only format \
                         this intake reads"
                    ),
                );
                return;
            }
            Ok(Opening::Stopping) => {
                // Not routed yet: the next run reads the opening again.
                let fdname = restored.or_else(|| self.store_fd(&conn, &peer, channel.as_deref()));
                self.save_pending(fdname.as_deref(), &pending, &peer);
                return;
            }
            Err(e) => {
                self.forget(restored.as_deref());
                crate::warning!("timberfs: socket intake: {id}: {e:#}");
                return;
            }
        };
        if from_stream.is_some() {
            channel = from_stream;
        }
        let who = match &channel {
            None => id.clone(),
            Some(c) => format!("{id} channel {c}"),
        };
        let grant = match self.grant_for(&file, channel.as_deref()) {
            Ok(g) => g,
            Err(e) => {
                self.forget(restored.as_deref());
                self.refuse(&who, format!("refusing {who}: {e:#}"));
                return;
            }
        };
        let tx = match self.route(&peer, grant) {
            Ok(tx) => tx,
            Err(e) => {
                self.forget(restored.as_deref());
                self.refuse(&who, format!("refusing {who}: {e:#}"));
                return;
            }
        };
        self.refused.lock().unwrap().remove(&who);

        let fdname = restored.or_else(|| self.store_fd(&conn, &peer, channel.as_deref()));
        let mut pump = Pump {
            pending,
            started: false,
        };
        match self.pump(&conn, &mut pump, &tx) {
            Ok(Ended::Eof) => self.forget(fdname.as_deref()),
            Ok(Ended::Stopping) => self.save_pending(fdname.as_deref(), &pump.pending, &peer),
            Err(e) => {
                self.forget(fdname.as_deref());
                crate::warning!("timberfs: socket intake: {who}: {e:#}");
            }
        }
    }

    /// The grant a connection on `channel` writes by.
    fn grant_for<'a>(
        &self,
        file: &'a GrantFile,
        channel: Option<&str>,
    ) -> anyhow::Result<&'a Grant> {
        if let Some(c) = channel {
            check_channel(c)?;
        }
        let Some(grant) = file.channel(channel) else {
            bail!(
                "the grant lists no [{}] and names no {FALLBACK}",
                channel.unwrap_or_default()
            );
        };
        Ok(grant)
    }

    /// Read until the connection's first record shows whether it is a
    /// stream-start naming a channel. What was read stays in `pending`.
    fn opening(&self, conn: &UnixStream, pending: &mut Vec<u8>) -> anyhow::Result<Opening> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if pending.first().is_some_and(|&b| b != 0x1e) {
                return Ok(Opening::NotRecords);
            }
            if let Some(channel) = stream_channel(pending) {
                return Ok(Opening::Channel(channel));
            }
            match self.read_some(conn, &mut buf)? {
                Got::Bytes(n) => pending.extend_from_slice(&buf[..n]),
                Got::Eof => return Ok(Opening::Channel(None)),
                Got::Stopping => return Ok(Opening::Stopping),
            }
        }
    }

    fn pump(
        &self,
        conn: &UnixStream,
        pump: &mut Pump,
        tx: &SyncSender<Msg>,
    ) -> anyhow::Result<Ended> {
        // Bytes read before routing, or saved by a previous run, come first.
        if !pump.feed(&[], tx)? {
            return Ok(Ended::Eof);
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match self.read_some(conn, &mut buf)? {
                Got::Stopping => return Ok(Ended::Stopping),
                Got::Eof => {
                    pump.finish()?;
                    return Ok(Ended::Eof);
                }
                Got::Bytes(n) => {
                    if !pump.feed(&buf[..n], tx)? {
                        return Ok(Ended::Eof);
                    }
                }
            }
        }
    }

    /// The next read, looking up every `POLL_MS` to see whether the process
    /// is stopping.
    fn read_some(&self, conn: &UnixStream, buf: &mut [u8]) -> std::io::Result<Got> {
        loop {
            if self.stopping.load(Ordering::Acquire) {
                return Ok(Got::Stopping);
            }
            let mut pfd = libc::pollfd {
                fd: conn.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, POLL_MS) };
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            match (&*conn).read(buf) {
                Ok(0) => return Ok(Got::Eof),
                Ok(n) => return Ok(Got::Bytes(n)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Leave a stopping connection's unparsed bytes for the next run.
    fn save_pending(&self, fdname: Option<&str>, pending: &[u8], peer: &Peer) {
        let Some(file) = fdname.and_then(|n| self.pending_file(n)) else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        if let Err(e) = std::fs::write(&file, pending) {
            crate::warning!(
                "timberfs: socket intake: {peer}: saving {} unread bytes to {}: {e}",
                pending.len(),
                file.display()
            );
        }
    }

    fn pending_file(&self, fdname: &str) -> Option<PathBuf> {
        Some(self.state.as_ref()?.join(format!("{fdname}.pending")))
    }

    /// Hand the connection to the fd store, named so a later run knows
    /// its peer and channel without asking the peer.
    fn store_fd(&self, conn: &UnixStream, peer: &Peer, channel: Option<&str>) -> Option<String> {
        let store = self.fdstore.as_ref()?;
        let n = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let name = fdname(self.epoch, n, peer, channel);
        match store.add(conn.as_raw_fd(), &name) {
            Ok(()) => Some(name),
            Err(e) => {
                self.refuse(
                    "fdstore",
                    format!("connections will not survive a restart: {e}"),
                );
                None
            }
        }
    }

    fn forget(&self, fdname: Option<&str>) {
        if let (Some(store), Some(name)) = (&self.fdstore, fdname) {
            let _ = store.remove(name);
            if let Some(file) = self.pending_file(name) {
                let _ = std::fs::remove_file(file);
            }
        }
    }

    /// Stop reading, let every connection save what it holds, then flush
    /// and close every store.
    pub fn shut_down(&self) {
        self.stopping.store(true, Ordering::Release);
        let deadline = Instant::now() + DRAIN;
        while self.active.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.close_all();
    }

    fn refuse(&self, key: &str, why: String) {
        if self.refused.lock().unwrap().insert(key.to_string()) {
            crate::warning!("timberfs: socket intake: {why}");
        }
    }

    /// The queue of the store `grant` gives `peer`, opening the store if
    /// this is its first connection.
    fn route(&self, peer: &Peer, grant: &Grant) -> anyhow::Result<SyncSender<Msg>> {
        let target = resolve(grant, peer, &self.forest_dir)?;
        let path = target.path();
        let id = peer.id();
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(lane) = lanes.get(&path) {
            if lane.peer != id {
                bail!(
                    "{} is written by {}, and one store takes one writer",
                    path.display(),
                    lane.peer
                );
            }
            return Ok(lane.tx.clone());
        }
        if !target.may_create && !crate::format::rings_path(&target.dir, &target.name).exists() {
            bail!("{} does not exist", path.display());
        }
        let writer = Writer::open(
            &path,
            &self.options,
            &store_declarations(&self.host, &target)?,
        )
        .map_err(|e| {
            crate::append::say(e.notices);
            anyhow::anyhow!("{}: {}", path.display(), e.reason)
        })?;
        claim(&target.dir, &target.name, &id)?;
        crate::note!("timberfs: socket intake: {id} writes {}", path.display());
        let (tx, rx) = sync_channel(LANE_DEPTH);
        let thread = thread::spawn(move || run_lane(writer, rx));
        lanes.insert(
            path,
            Lane {
                peer: id,
                tx: tx.clone(),
                thread,
            },
        );
        Ok(tx)
    }

    /// Flush and close every store.
    pub fn close_all(&self) {
        let lanes = std::mem::take(&mut *self.lanes.lock().unwrap());
        for lane in lanes.values() {
            let _ = lane.tx.send(Msg::Close);
        }
        for (_, lane) in lanes {
            let _ = lane.thread.join();
        }
    }
}

/// One store takes one writer, recorded by its [`Peer::id`] in the manifest,
/// so it holds across restarts and against any other intake routing into
/// the same store.
fn claim(dir: &Path, name: &str, peer: &str) -> anyhow::Result<()> {
    let mut map = crate::bark::load(dir, name).unwrap_or_default();
    match map.get(crate::bark::ROUTED_FROM).and_then(|v| v.as_str()) {
        Some(held) if held == peer => Ok(()),
        Some(held) => bail!(
            "{} is written by {held:?}, and one store takes one source",
            dir.join(name).display()
        ),
        None => {
            map.insert(
                crate::bark::ROUTED_FROM.to_string(),
                serde_json::Value::String(peer.to_string()),
            );
            crate::bark::save(dir, name, &map)
        }
    }
}

fn run_lane(mut w: Writer, rx: Receiver<Msg>) {
    let name = w.dir().join(w.name()).display().to_string();
    let indexing = Arc::new(AtomicBool::new(false));
    let mut next_tick = Instant::now() + TICK;
    loop {
        let wait = next_tick.saturating_duration_since(Instant::now());
        let mut closing = false;
        match rx.recv_timeout(wait) {
            Ok(Msg::Close) | Err(RecvTimeoutError::Disconnected) => closing = true,
            Ok(msg) => {
                write(&mut w, &name, msg);
                loop {
                    match rx.try_recv() {
                        Ok(Msg::Close) => {
                            closing = true;
                            break;
                        }
                        Ok(msg) => write(&mut w, &name, msg),
                        Err(_) => break,
                    }
                }
                let _ = w.publish();
                crate::append::say(w.take_notices());
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if closing {
            break;
        }
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            let mut tick = w.tick();
            let job = tick.index.take();
            crate::append::report_tick(&name, tick);
            if let Some(job) = job {
                if !indexing.swap(true, Ordering::AcqRel) {
                    let (name, indexing) = (name.clone(), Arc::clone(&indexing));
                    thread::spawn(move || {
                        crate::append::run_index_job(
                            &name,
                            Some(job),
                            "background grain extend failed",
                        );
                        indexing.store(false, Ordering::Release);
                    });
                }
            }
        }
    }
    crate::append::report_tick(&name, w.close());
}

fn write(w: &mut Writer, name: &str, msg: Msg) {
    let result = match msg {
        Msg::Entry { first, last, data } => w.append_windowed(first, last, &data),
        Msg::Close => return,
    };
    if let Err(e) = result {
        crate::store::exit_if_broken(&e);
        crate::warning!("timberfs: socket intake: {name}: {e}");
    }
}

enum Ended {
    Eof,
    Stopping,
}

enum Got {
    Bytes(usize),
    Eof,
    Stopping,
}

enum Opening {
    /// The channel the stream-start names, if the stream opens with one.
    Channel(Option<String>),
    /// The bytes are not a timberfs-records(5) stream.
    NotRecords,
    Stopping,
}

/// One connection's bytes not yet turned into entries.
struct Pump {
    pending: Vec<u8>,
    started: bool,
}

impl Pump {
    /// Take `bytes` and send every whole entry. False when the store has
    /// closed.
    fn feed(&mut self, bytes: &[u8], tx: &SyncSender<Msg>) -> anyhow::Result<bool> {
        self.pending.extend_from_slice(bytes);
        let mut at = 0;
        let mut open = true;
        while let Some((used, entry)) = next_record(&self.pending[at..], &mut self.started)? {
            at += used;
            if let Some(msg) = entry {
                if tx.send(msg).is_err() {
                    open = false;
                    break;
                }
            }
        }
        self.pending.drain(..at);
        Ok(open)
    }

    /// The end of the stream: a record cut short is said.
    fn finish(&self) -> anyhow::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        bail!(
            "the connection closed {} bytes into a record, which is dropped",
            self.pending.len()
        )
    }
}

/// The next whole record in `buf`: how many bytes it used, and the entry
/// it carries. None when `buf` holds less than a record.
fn next_record(buf: &[u8], started: &mut bool) -> anyhow::Result<Option<(usize, Option<Msg>)>> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] != 0x1e {
        bail!("not a timberfs-records(5) stream, the only format this intake reads");
    }
    let Some(nul) = memchr::memchr(0, buf) else {
        if buf.len() as u64 > crate::records::MAX_RECORD_HEADER {
            bail!(
                "a record header longer than {} bytes",
                crate::records::MAX_RECORD_HEADER
            );
        }
        return Ok(None);
    };
    let (kind, fields) = header(&buf[1..nul]);
    let number = |key: &[u8]| -> Option<u64> {
        let (_, v) = fields.iter().find(|(k, _)| *k == key)?;
        std::str::from_utf8(v).ok()?.parse().ok()
    };
    if kind == b"stream-start" {
        let v = fields.iter().find(|(k, _)| *k == b"v").map(|(_, v)| *v);
        if v != Some(b"1".as_slice()) {
            bail!(
                "record stream version {:?} is newer than this timberfs",
                v.map(String::from_utf8_lossy)
            );
        }
        *started = true;
    }
    if kind != b"entry" && kind != b"chunk" {
        return Ok(Some((nul + 1, None)));
    }
    let Some(len) = number(b"len") else {
        bail!("{} record without len", String::from_utf8_lossy(kind));
    };
    let len = len as usize;
    if len > MAX_ENTRY {
        bail!("a record of {len} bytes is over the {MAX_ENTRY}-byte limit");
    }
    let end = nul + 1 + len + 1;
    if buf.len() < end {
        return Ok(None);
    }
    if kind == b"chunk" {
        return Ok(Some((end, None)));
    }
    let (first, last) = match (number(b"wf"), number(b"wl")) {
        (Some(a), Some(b)) => (a, b),
        _ => {
            let now = crate::store::now_ms();
            (now, now)
        }
    };
    let data = buf[nul + 1..nul + 1 + len].to_vec();
    Ok(Some((end, Some(Msg::Entry { first, last, data }))))
}

/// A record header's kind and its fields.
#[allow(clippy::type_complexity)]
fn header(hdr: &[u8]) -> (&[u8], Vec<(&[u8], &[u8])>) {
    let mut parts = hdr.split(|&b| b == 0x1f);
    let kind = parts.next().unwrap_or_default();
    let fields = parts
        .filter_map(|p| {
            let eq = memchr::memchr(b'=', p)?;
            Some((&p[..eq], &p[eq + 1..]))
        })
        .collect();
    (kind, fields)
}

/// The channel a stream-start at the head of `buf` names. None while `buf`
/// holds too little to tell; Some(None) when the stream does not open with
/// a stream-start, or that names no channel.
fn stream_channel(buf: &[u8]) -> Option<Option<String>> {
    if *buf.first()? != 0x1e {
        return Some(None);
    }
    let Some(nul) = memchr::memchr(0, buf) else {
        return (buf.len() as u64 > crate::records::MAX_RECORD_HEADER).then_some(None);
    };
    let (kind, fields) = header(&buf[1..nul]);
    if kind != b"stream-start" {
        return Some(None);
    }
    Some(
        fields
            .iter()
            .find(|(k, _)| *k == b"channel")
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned()),
    )
}

/// `c<epoch>.<n>-<unit>+<channel>` for a unit, `c<epoch>.<n>=lxc.<name>`
/// for a container: '=' is in no unit name. The ':' a unit may hold but an
/// fd name may not is written `%3a`, and `+<channel>` is there when the
/// connection has one. The name is also a file name in the state directory,
/// so it holds no '/'.
fn fdname(epoch: u64, n: usize, peer: &Peer, channel: Option<&str>) -> String {
    let id = format!("c{epoch:x}.{n}");
    let channel = channel.map(|c| format!("+{c}")).unwrap_or_default();
    let who = match peer {
        Peer::Unit(u) => format!("-{}", u.name.replace(':', "%3a")),
        Peer::Lxc(name) => format!("=lxc.{name}"),
    };
    let name = format!("{id}{who}{channel}");
    if name.len() <= FDNAME_MAX {
        name
    } else {
        // Too long to carry the peer: a restart asks the peer again.
        format!("{id}{channel}")
    }
}

/// The peer and channel an fd name carries; None when it does not name a
/// connection.
fn parse_fdname(name: &str) -> Option<(Option<Peer>, Option<String>)> {
    let rest = name.strip_prefix('c')?;
    let (epoch, _) = rest.split_once('.')?;
    if epoch.is_empty() || !epoch.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let (rest, channel) = match rest.rsplit_once('+') {
        Some((r, c)) if check_channel(c).is_ok() => (r, Some(c.to_string())),
        _ => (rest, None),
    };
    let peer = match rest.find(['-', '=']).map(|i| rest.split_at(i)) {
        Some((_, who)) => match who.strip_prefix("=lxc.") {
            Some(name) => Peer::lxc(name).ok(),
            None => who
                .strip_prefix('-')
                .and_then(|u| Unit::parse(&u.replace("%3a", ":")).ok())
                .map(Peer::Unit),
        },
        None => None,
    };
    Some((peer, channel))
}

const FDNAME_MAX: usize = 255;

/// systemd's notify socket, for its fd store.
pub struct FdStore {
    addr: libc::sockaddr_un,
    addr_len: libc::socklen_t,
}

impl FdStore {
    /// From `$NOTIFY_SOCKET`; None when systemd is not listening.
    pub fn from_env() -> Option<FdStore> {
        let path = std::env::var_os("NOTIFY_SOCKET")?;
        let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        if bytes.is_empty() || bytes.len() >= addr.sun_path.len() {
            return None;
        }
        for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
            *dst = *src as libc::c_char;
        }
        // An abstract address is written with a leading '@'.
        if bytes[0] == b'@' {
            addr.sun_path[0] = 0;
        }
        let addr_len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len()) as libc::socklen_t;
        Some(FdStore { addr, addr_len })
    }

    fn add(&self, fd: RawFd, name: &str) -> std::io::Result<()> {
        self.send(&format!("FDSTORE=1\nFDNAME={name}\n"), Some(fd))
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        self.send(&format!("FDSTOREREMOVE=1\nFDNAME={name}\n"), None)
    }

    fn send(&self, state: &str, fd: Option<RawFd>) -> std::io::Result<()> {
        let sock = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if sock < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sock = unsafe { OwnedFd::from_raw_fd(sock) };
        let mut iov = libc::iovec {
            iov_base: state.as_ptr() as *mut libc::c_void,
            iov_len: state.len(),
        };
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; space];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_name = &self.addr as *const libc::sockaddr_un as *mut libc::c_void;
        msg.msg_namelen = self.addr_len;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if let Some(fd) = fd {
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut libc::c_int, fd);
            }
        }
        if unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

/// What systemd passed: the listening socket, and the connections a
/// previous run left in the fd store, by name.
struct Passed {
    listener: Option<UnixListener>,
    connections: Vec<(UnixStream, String)>,
}

fn passed_fds() -> Passed {
    let mut passed = Passed {
        listener: None,
        connections: Vec::new(),
    };
    let ours = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|p| p.parse::<u32>().ok())
        == Some(std::process::id());
    let count = std::env::var("LISTEN_FDS")
        .ok()
        .and_then(|n| n.parse::<i32>().ok())
        .unwrap_or(0);
    if !ours || count < 1 {
        return passed;
    }
    let names = std::env::var("LISTEN_FDNAMES").unwrap_or_default();
    let mut names = names.split(':');
    for fd in 3..3 + count {
        let name = names.next().unwrap_or_default().to_string();
        if parse_fdname(&name).is_some() {
            passed
                .connections
                .push((unsafe { UnixStream::from_raw_fd(fd) }, name));
        } else if passed.listener.is_none() {
            passed.listener = Some(unsafe { UnixListener::from_raw_fd(fd) });
        } else {
            unsafe { libc::close(fd) };
        }
    }
    for var in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        std::env::remove_var(var);
    }
    passed
}

/// The socket to bind when systemd passed none.
fn bind(listen: Option<&Path>) -> anyhow::Result<UnixListener> {
    let Some(path) = listen else {
        bail!("not socket-activated, so --listen PATH is needed");
    };
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        std::fs::remove_file(path).with_context(|| format!("removing stale {}", path.display()))?;
    }
    UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))
}

pub struct RunOpts {
    pub etc: PathBuf,
    pub listen: Option<PathBuf>,
    /// Where a graceful stop leaves unread bytes for the next run.
    pub state: PathBuf,
    pub exit_on_upgrade: bool,
}

pub fn cmd_socket_intake(opts: &RunOpts) -> anyhow::Result<()> {
    load_defaults(&opts.etc)?;
    let passed = passed_fds();
    let listener = match passed.listener {
        Some(l) => l,
        None => bind(opts.listen.as_deref())?,
    };
    let options = Options {
        holder: "socket intake".to_string(),
        cancelled: crate::append::stopping,
        ..Options::default()
    };
    let mut server = Server::new(
        &opts.etc,
        options,
        Box::new(crate::forest::dir_of),
        Box::new(identify),
    );
    if let Some(store) = FdStore::from_env() {
        std::fs::create_dir_all(&opts.state)
            .with_context(|| format!("creating {}", opts.state.display()))?;
        clear_stale_state(&opts.state, &passed.connections);
        server = server.keep_connections(store, &opts.state);
    }
    let server = Arc::new(server);
    crate::append::install_signal_handlers();
    let watch = if opts.exit_on_upgrade {
        crate::store::BinaryWatch::current()
    } else {
        None
    };
    {
        let server = Arc::clone(&server);
        thread::spawn(move || loop {
            thread::sleep(TICK);
            let code = if crate::append::stopping() {
                0
            } else if watch.as_ref().is_some_and(|w| w.changed()) {
                crate::store::EXIT_BINARY_UPGRADED
            } else {
                continue;
            };
            server.shut_down();
            std::process::exit(code);
        });
    }
    crate::note!(
        "timberfs: socket intake: granting from {}{}",
        opts.etc.join(CONF_DIR).display(),
        match passed.connections.len() {
            0 => String::new(),
            n => format!(", resuming {n} connection(s)"),
        }
    );
    for (conn, name) in passed.connections {
        let server = Arc::clone(&server);
        thread::spawn(move || server.serve(conn, Some(name)));
    }
    for conn in listener.incoming() {
        match conn {
            Ok(conn) => {
                let server = Arc::clone(&server);
                thread::spawn(move || server.serve(conn, None));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => crate::warning!("timberfs: socket intake: accept: {e}"),
        }
    }
    Ok(())
}

/// Saved bytes whose connection did not come back are dropped.
fn clear_stale_state(state: &Path, connections: &[(UnixStream, String)]) {
    let Ok(entries) = std::fs::read_dir(state) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(fdname) = name.to_str().and_then(|n| n.strip_suffix(".pending")) else {
            continue;
        };
        if !connections.iter().any(|(_, n)| n == fdname) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str) -> Unit {
        Unit::parse(name).unwrap()
    }

    fn peer(id: &str) -> Peer {
        Peer::parse(id).unwrap()
    }

    fn id_of(cgroup: &str) -> Option<String> {
        peer_of_cgroup(cgroup).map(|p| p.id())
    }

    #[test]
    fn unit_names_follow_systemds_rules() {
        for good in [
            "nginx.service",
            "foo@bar.service",
            "foo@.service",
            "a-b_c:d\\x2de.scope",
        ] {
            Unit::parse(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "",
            "nginx",
            "nginx.conf",
            ".service",
            "@bar.service",
            "a@b@c.service",
            "../etc.service",
            "a/b.service",
            "a b.service",
        ] {
            assert!(Unit::parse(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(Unit::parse(&format!("{}.service", "a".repeat(250))).is_err());
    }

    #[test]
    fn an_instance_knows_its_template() {
        let u = unit("foo@bar.service");
        assert_eq!(u.instance(), Some("bar"));
        assert_eq!(u.template().as_deref(), Some("foo@.service"));
        assert_eq!(u.stem(), "foo@bar");
        assert_eq!(unit("nginx.service").template(), None);
        assert!(unit("foo@.service").is_template());
    }

    #[test]
    fn the_unit_is_the_first_below_the_slices() {
        let v2 = "0::/system.slice/nginx.service\n";
        assert_eq!(id_of(v2).unwrap(), "nginx.service");

        let nested = "0::/system.slice/app.slice/checkout.service/worker\n";
        assert_eq!(id_of(nested).unwrap(), "checkout.service");
    }

    #[test]
    fn a_unit_named_inside_a_delegated_subtree_is_not_that_unit() {
        let spoof = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/checkout.service\n";
        assert_eq!(id_of(spoof).unwrap(), "user@1000.service");

        let container = "0::/system.slice/lxc.service/lxc.payload/system.slice/checkout.service\n";
        assert_eq!(id_of(container).unwrap(), "lxc.service");
    }

    #[test]
    fn cgroup_v1_reads_the_systemd_hierarchy() {
        let v1 = "12:pids:/system.slice/nginx.service\n\
                  3:cpu,cpuacct:/\n\
                  1:name=systemd:/system.slice/nginx.service\n";
        assert_eq!(id_of(v1).unwrap(), "nginx.service");
        let escaped = "1:name=systemd:/system.slice/_cpu.service\n";
        assert_eq!(id_of(escaped).unwrap(), "cpu.service");
    }

    #[test]
    fn a_container_is_its_payload_cgroup() {
        let id = |c: &str| id_of(c).unwrap_or_else(|| panic!("{c:?} resolves to nothing"));
        assert_eq!(
            id("0::/lxc.payload.web01/system.slice/nginx.service\n"),
            "lxc:web01"
        );
        assert_eq!(id("0::/lxc.payload.proj_web01\n"), "lxc:proj_web01");
        assert_eq!(id("0::/machine.slice/lxc.payload.x/init.scope\n"), "lxc:x");
        assert_eq!(
            id("1:name=systemd:/lxc.payload.web01/init.scope\n"),
            "lxc:web01"
        );
        // A valid unit name, but the prefix decides first.
        assert_eq!(id("0::/lxc.payload.service\n"), "lxc:service");
        assert_eq!(id("0::/lxc.payload.web.prod/init.scope\n"), "lxc:web.prod");
        assert_eq!(
            id("0::/lxc.payload.foo.slice/init.scope\n"),
            "lxc:foo.slice"
        );
        // Whatever made the cgroup, its name says container.
        assert_eq!(
            id("0::/system.slice/lxc.payload.web.service\n"),
            "lxc:web.service"
        );
    }

    #[test]
    fn a_container_named_below_a_unit_is_that_unit() {
        let delegated = "0::/system.slice/lxc.service/lxc.payload.victim/init.scope\n";
        assert_eq!(id_of(delegated).unwrap(), "lxc.service");
        let unprivileged = "0::/user.slice/user-1000.slice/user@1000.service/lxc.payload.victim\n";
        assert_eq!(id_of(unprivileged).unwrap(), "user@1000.service");
    }

    #[test]
    fn a_container_name_that_cannot_be_a_file_name_is_refused() {
        for text in [
            "0::/lxc.payload.\n",
            "0::/lxc.payload.a b\n",
            "0::/lxc.payload.a:b\n",
            "0::/lxc.payload..hidden\n",
            "0::/lxc.payload..\n",
        ] {
            assert_eq!(peer_of_cgroup(text), None, "{text:?}");
        }
        assert!(Peer::parse("lxc:a/b").is_err());
        assert!(Peer::parse("lxc:a+b").is_err());
        assert!(Peer::parse(&format!("lxc:{}", "a".repeat(250))).is_ok());
        assert!(Peer::parse(&format!("lxc:{}", "a".repeat(251))).is_err());
    }

    #[test]
    fn no_unit_is_none() {
        for text in [
            "",
            "0::/\n",
            "0::/user.slice/user-1000.slice\n",
            "0::/system.slice/not a unit\n",
            "0::/system.slice/foo@.service\n",
        ] {
            assert_eq!(peer_of_cgroup(text), None, "{text:?}");
        }
        assert_eq!(id_of("0::/init.scope\n").unwrap(), "init.scope");
    }

    fn main_grant(text: &str, templated: bool, d: &Defaults) -> anyhow::Result<Grant> {
        Ok(parse_grant(text, templated, d)?.main)
    }

    fn grant(text: &str) -> anyhow::Result<Grant> {
        main_grant(text, false, &Defaults::default())
    }

    #[test]
    fn an_empty_file_is_a_complete_grant() {
        let g = grant("# nothing\n").unwrap();
        assert_eq!(
            g,
            Grant {
                locate: Locate::Named {
                    forest: "default".into(),
                    store: None
                },
                declare: vec![],
                channel: None,
            }
        );
    }

    #[test]
    fn the_unit_file_overrides_the_defaults() {
        let d = parse_defaults("FOREST=apps\nDECLARE=retain=90d index=true\n").unwrap();
        let inherited = main_grant("", false, &d).unwrap();
        assert_eq!(inherited.declare, vec!["retain=90d", "index=true"]);
        assert_eq!(
            inherited.locate,
            Locate::Named {
                forest: "apps".into(),
                store: None
            }
        );
        let own = main_grant("DECLARE=retain=365d\nFOREST=other\n", false, &d).unwrap();
        assert_eq!(own.declare, vec!["retain=365d"]);
        assert_eq!(
            own.locate,
            Locate::Named {
                forest: "other".into(),
                store: None
            }
        );
    }

    #[test]
    fn conflicting_and_unknown_keys_are_refused() {
        for (text, says) in [
            ("STORE_PATH=/a/b.log\nSTORE=x\n", "STORE cannot"),
            ("STORE_PATH=/a/b.log\nFOREST=x\n", "FOREST cannot"),
            ("STORE_PATH=/a/b.log\nSELECT=[a=b]\n", "SELECT cannot"),
            ("SELECT=[a=b]\nSTORE=x\n", "STORE cannot"),
            ("SELECT=[a=b]\nDECLARE=retain=1d\n", "nothing to seed"),
            ("STORE_PATH=relative.log\n", "absolute"),
            ("STORE=a/b\n", "not allowed"),
            ("STORE=x\nSTORE=y\n", "already set"),
            ("SOURCE=/x\n", "unknown key"),
            ("FORMAT=records\n", "unknown key"),
            ("SELECT=[a=b\n", "SELECT"),
            ("STORE=foo-%I\n", "%I is not"),
            ("STORE=foo-%i\n", "only a unit file for a template"),
            ("nonsense\n", "KEY=VALUE"),
        ] {
            let err = format!("{:#}", grant(text).unwrap_err());
            assert!(err.contains(says), "{text:?}: {err}");
        }
        let err = parse_defaults("STORE=x\n").unwrap_err().to_string();
        assert!(err.contains("belongs in that peer's grant file"), "{err}");
    }

    fn forests(name: &str) -> anyhow::Result<PathBuf> {
        match name {
            "default" => Ok(PathBuf::from("/var/log/timberfs")),
            _ => bail!("no forest named `{name}`"),
        }
    }

    #[test]
    fn a_named_store_lands_in_its_forest() {
        let t = resolve(&grant("").unwrap(), &peer("checkout.service"), forests).unwrap();
        assert_eq!(
            t.path(),
            PathBuf::from("/var/log/timberfs/checkout/checkout.log")
        );
        assert!(t.may_create);

        let t = resolve(
            &grant("STORE=shop\n").unwrap(),
            &peer("checkout.service"),
            forests,
        )
        .unwrap();
        assert_eq!(t.path(), PathBuf::from("/var/log/timberfs/shop/shop.log"));

        let err = resolve(
            &grant("FOREST=nope\n").unwrap(),
            &peer("x.service"),
            forests,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no forest"), "{err}");
    }

    #[test]
    fn a_template_expands_the_instance() {
        let d = Defaults::default();
        let by_path = main_grant("STORE_PATH=/var/log/timberfs/foo/%i.log\n", true, &d).unwrap();
        let t = resolve(&by_path, &peer("foo@bar.service"), forests).unwrap();
        assert_eq!(t.dir, PathBuf::from("/var/log/timberfs/foo"));
        assert_eq!(t.name, "bar.log");

        let by_name = main_grant("STORE=foo-%i\n", true, &d).unwrap();
        let t = resolve(&by_name, &peer("foo@bar.service"), forests).unwrap();
        assert_eq!(
            t.path(),
            PathBuf::from("/var/log/timberfs/foo-bar/foo-bar.log")
        );

        let literal = main_grant("STORE=100%%-%i\n", true, &d).unwrap();
        let t = resolve(&literal, &peer("foo@x.service"), forests).unwrap();
        assert_eq!(t.name, "100%-x.log");
    }

    #[test]
    fn an_expansion_cannot_leave_the_path() {
        let g = main_grant("STORE_PATH=/srv/%i/x.log\n", true, &Defaults::default()).unwrap();
        // systemd escapes a leading '.' in an instance, so this is a forged
        // name; it is still refused.
        let err = resolve(&g, &peer("foo@...service"), forests);
        assert!(err.is_err());
    }

    #[test]
    fn find_grant_falls_back_to_the_template() {
        let etc = tempdir();
        let d = etc.join(CONF_DIR).join(UNIT_DIR);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(etc.join(DEFAULTS_FILE), "DECLARE=retain=1d\n").unwrap();
        std::fs::write(d.join("foo@.service.conf"), "STORE=foo-%i\n").unwrap();
        std::fs::write(d.join("foo@special.service.conf"), "STORE=special\n").unwrap();
        std::fs::write(d.join("plain.service.conf"), "").unwrap();

        let g = find_grant(&etc, &peer("foo@bar.service"))
            .unwrap()
            .unwrap()
            .main;
        assert_eq!(g.declare, vec!["retain=1d"]);
        assert_eq!(
            g.locate,
            Locate::Named {
                forest: "default".into(),
                store: Some("foo-%i".into())
            }
        );
        let g = find_grant(&etc, &peer("foo@special.service"))
            .unwrap()
            .unwrap()
            .main;
        assert!(matches!(g.locate, Locate::Named { store: Some(ref s), .. } if s == "special"));
        assert!(find_grant(&etc, &peer("plain.service")).unwrap().is_some());
        assert!(find_grant(&etc, &peer("other.service")).unwrap().is_none());
        assert!(find_grant(&etc, &peer("bar@baz.service"))
            .unwrap()
            .is_none());

        std::fs::write(d.join("broken.service.conf"), "STORE=a/b\n").unwrap();
        let err = format!(
            "{:#}",
            find_grant(&etc, &peer("broken.service")).unwrap_err()
        );
        assert!(err.contains("broken.service.conf"), "{err}");
        let _ = std::fs::remove_dir_all(&etc);
    }

    #[test]
    fn a_container_has_its_own_grant_directory() {
        let etc = tempdir();
        let dir = etc.join(CONF_DIR).join(LXC_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("web01.conf"), "[err]\n").unwrap();
        std::fs::write(dir.join("bad.conf"), "STORE=x-%i\n").unwrap();

        let web = peer("lxc:web01");
        let g = find_grant(&etc, &web).unwrap().unwrap();
        let t = resolve(&g.main, &web, forests).unwrap();
        assert_eq!(t.name, "web01.log");
        let t = resolve(&g.channels["err"], &web, forests).unwrap();
        assert_eq!(t.name, "web01-err.log");

        assert!(find_grant(&etc, &peer("lxc:other")).unwrap().is_none());
        // A unit of the same name is not granted by the container's file.
        let unit_dir = etc.join(CONF_DIR).join(UNIT_DIR);
        std::fs::create_dir_all(&unit_dir).unwrap();
        assert!(find_grant(&etc, &peer("web01.service")).unwrap().is_none());
        let err = format!("{:#}", find_grant(&etc, &peer("lxc:bad")).unwrap_err());
        assert!(err.contains("%i"), "{err}");
    }

    #[test]
    fn a_selector_resolves_to_exactly_one_existing_store() {
        let forest = tempdir();
        for (store, labels) in [
            ("a", &["service=foo", "instance=one"][..]),
            ("b", &["service=foo", "instance=two"][..]),
            ("c", &["service=foo", "instance=two"][..]),
        ] {
            let dest = forest.join(store).join(format!("{store}.log"));
            let sets: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
            crate::bark::cmd_create(&dest, false, false, None, None, false, &sets, false).unwrap();
        }
        let in_forest = |_: &str| Ok(forest.clone());
        let g = main_grant(
            "SELECT=[service=foo,instance=%i]\n",
            true,
            &Defaults::default(),
        )
        .unwrap();

        let t = resolve(&g, &peer("foo@one.service"), in_forest).unwrap();
        assert_eq!(t.path(), forest.join("a").join("a.log"));
        assert!(!t.may_create);

        let none = resolve(&g, &peer("foo@three.service"), in_forest).unwrap_err();
        assert!(none.to_string().contains("matches no store"), "{none}");

        let many = resolve(&g, &peer("foo@two.service"), in_forest).unwrap_err();
        assert!(many.to_string().contains("matches 2 stores"), "{many}");
        let _ = std::fs::remove_dir_all(&forest);
    }

    /// A server whose peers are whoever `who` names, writing into `forest`.
    fn server(etc: &Path, forest: &Path, who: Arc<Mutex<String>>) -> Server {
        let forest = forest.to_path_buf();
        Server::new(
            etc,
            Options::default(),
            Box::new(move |_| Ok(forest.clone())),
            Box::new(move |_| Peer::parse(&who.lock().unwrap())),
        )
    }

    fn connect(server: &Server, who: &Mutex<String>, unit: &str, bytes: &[u8]) {
        *who.lock().unwrap() = unit.to_string();
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        std::io::Write::write_all(&mut ours, bytes).unwrap();
        drop(ours);
        server.serve(theirs, None);
    }

    #[test]
    fn one_store_takes_one_unit() {
        let etc = tempdir();
        let forest = tempdir();
        let units = etc.join(CONF_DIR).join(UNIT_DIR);
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(units.join("a.service.conf"), "STORE=shared\n").unwrap();
        std::fs::write(units.join("b.service.conf"), "STORE=shared\n").unwrap();
        let who = Arc::new(Mutex::new(String::new()));
        let s = server(&etc, &forest, Arc::clone(&who));

        connect(&s, &who, "a.service", &records(None, &["from a"]));
        connect(&s, &who, "a.service", &records(None, &["a again"]));
        assert!(s.refused.lock().unwrap().is_empty());
        connect(&s, &who, "b.service", &records(None, &["from b"]));
        assert!(s.refused.lock().unwrap().contains("b.service"));
        s.close_all();

        // And across a restart, from the manifest.
        let s = server(&etc, &forest, Arc::clone(&who));
        connect(&s, &who, "b.service", &records(None, &["from b"]));
        assert!(s.refused.lock().unwrap().contains("b.service"));
        s.close_all();
        let _ = std::fs::remove_dir_all(&etc);
        let _ = std::fs::remove_dir_all(&forest);
    }

    #[test]
    fn a_unit_and_a_container_do_not_share_a_store() {
        let etc = tempdir();
        let forest = tempdir();
        let units = etc.join(CONF_DIR).join(UNIT_DIR);
        let lxc = etc.join(CONF_DIR).join(LXC_DIR);
        std::fs::create_dir_all(&units).unwrap();
        std::fs::create_dir_all(&lxc).unwrap();
        std::fs::write(lxc.join("web01.conf"), "STORE=shared\n[err]\n").unwrap();
        std::fs::write(units.join("a.service.conf"), "STORE=shared\n").unwrap();
        let who = Arc::new(Mutex::new(String::new()));
        let s = server(&etc, &forest, Arc::clone(&who));

        connect(&s, &who, "lxc:web01", &records(None, &["from web01"]));
        connect(&s, &who, "lxc:web01", &records(Some("err"), &["web01 err"]));
        assert!(s.refused.lock().unwrap().is_empty());
        let err = forest.join("web01-err");
        assert!(crate::format::rings_path(&err, "web01-err.log").exists());
        connect(&s, &who, "a.service", &records(None, &["from a"]));
        assert!(s.refused.lock().unwrap().contains("a.service"));
        s.close_all();

        let s = server(&etc, &forest, Arc::clone(&who));
        connect(&s, &who, "a.service", &records(None, &["from a"]));
        assert!(s.refused.lock().unwrap().contains("a.service"));
        s.close_all();
        let bark = crate::bark::load(&forest.join("shared"), "shared.log").unwrap();
        assert_eq!(bark[crate::bark::ROUTED_FROM], "lxc:web01");
        let _ = std::fs::remove_dir_all(&etc);
        let _ = std::fs::remove_dir_all(&forest);
    }

    #[test]
    fn a_selector_never_creates_and_a_missing_grant_refuses() {
        let etc = tempdir();
        let forest = tempdir();
        let units = etc.join(CONF_DIR).join(UNIT_DIR);
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(units.join("sel.service.conf"), "SELECT=[service=sel]\n").unwrap();
        let who = Arc::new(Mutex::new(String::new()));
        let s = server(&etc, &forest, Arc::clone(&who));

        connect(&s, &who, "sel.service", b"");
        connect(&s, &who, "nobody.service", b"");
        let refused = s.refused.lock().unwrap().clone();
        assert!(refused.contains("sel.service") && refused.contains("nobody.service"));
        assert_eq!(
            std::fs::read_dir(&forest).unwrap().count(),
            0,
            "nothing created"
        );
        let _ = std::fs::remove_dir_all(&etc);
        let _ = std::fs::remove_dir_all(&forest);
    }

    #[test]
    fn sections_are_channels_that_inherit_the_preamble() {
        let d = parse_defaults("FOREST=apps\n").unwrap();
        let file = parse_grant(
            "STORE=exim-main\nDECLARE=index=true retain=90d\nFALLBACK=other\n\n\
             [reject]\nSTORE=exim-reject\nDECLARE=retain=365d\n\n\
             [panic]\n\n[other]\nSTORE=exim-other\n",
            false,
            &d,
        )
        .unwrap();
        assert_eq!(file.fallback.as_deref(), Some("other"));
        let reject = &file.channels["reject"];
        assert_eq!(reject.declare, vec!["retain=365d"]);
        assert_eq!(
            reject.locate,
            Locate::Named {
                forest: "apps".into(),
                store: Some("exim-reject".into())
            }
        );
        let panic = &file.channels["panic"];
        assert_eq!(panic.declare, vec!["index=true", "retain=90d"]);

        let main = file.channel(None).unwrap();
        assert_eq!(main.channel, None);
        assert_eq!(file.channel(Some("reject")).unwrap(), reject);
        let unknown = file.channel(Some("nope")).unwrap();
        assert_eq!(unknown.channel.as_deref(), Some("other"));

        let in_forest = |_: &str| Ok(PathBuf::from("/var/log/timberfs"));
        let t = resolve(panic, &peer("exim.service"), in_forest).unwrap();
        assert_eq!(
            t.path(),
            PathBuf::from("/var/log/timberfs/exim-panic/exim-panic.log")
        );

        let strict = parse_grant("[a]\n", false, &Defaults::default()).unwrap();
        assert!(strict.channel(Some("b")).is_none());
        assert!(strict.channel(Some("a")).is_some());
    }

    #[test]
    fn a_section_expands_the_instance() {
        let file = parse_grant("[err]\nSTORE=foo-%i-err\n", true, &Defaults::default()).unwrap();
        let t = resolve(&file.channels["err"], &peer("foo@bar.service"), forests).unwrap();
        assert_eq!(t.name, "foo-bar-err.log");
    }

    #[test]
    fn malformed_sections_are_refused() {
        for (text, says) in [
            ("FALLBACK=x\n[y]\n", "names no section"),
            ("[y]\nFALLBACK=y\n", "belongs in a grant file's preamble"),
            ("[a.b]\n", "not allowed"),
            ("[]\n", "1 to 64"),
            ("[a]\n[a]\n", "already declared"),
            ("[a\n", "ends with ']'"),
            ("[a]\nSTORE=x-%i\n", "only a unit file for a template"),
            ("[a]\nSTORE=x\nSTORE=y\n", "already set"),
            ("[a]\nSELECT=[a=b]\nSTORE=x\n", "STORE cannot"),
        ] {
            let err = format!("{:#}", grant(text).unwrap_err());
            assert!(err.contains(says), "{text:?}: {err}");
        }
        let err = parse_defaults("[a]\n").unwrap_err().to_string();
        assert!(err.contains("sections belong in a grant file"), "{err}");
    }

    #[test]
    fn an_fd_name_carries_the_peer_and_channel() {
        for p in [
            peer("a:b@c.service"),
            peer("lxc:web-01"),
            peer("lxc:proj_web01"),
            peer("lxc:service"),
            peer("lxc:web.prod"),
            peer("lxc:foo.slice"),
        ] {
            for channel in [None, Some("reject")] {
                let name = fdname(0xabc, 7, &p, channel);
                assert!(!name.contains(':') && !name.contains('/'), "{name}");
                let (got, ch) = parse_fdname(&name).unwrap();
                assert_eq!(got, Some(p.clone()), "{name}");
                assert_eq!(ch.as_deref(), channel);
            }
        }
        let long = peer(&format!("{}.service", "x".repeat(240)));
        let (got, ch) = parse_fdname(&fdname(1, 2, &long, Some("err"))).unwrap();
        assert_eq!((got, ch.as_deref()), (None, Some("err")));
        assert_eq!(parse_fdname("c1.0"), Some((None, None)));
        for not_ours in ["listen", "reject", "c-x", "cz.1-a.service"] {
            assert_eq!(parse_fdname(not_ours), None, "{not_ours}");
        }
    }

    #[test]
    fn the_opening_stream_start_names_the_channel() {
        let start = b"\x1estream-start\x1fv=1\x1fchannel=reject\0".as_slice();
        assert_eq!(stream_channel(b""), None);
        assert_eq!(stream_channel(&start[..10]), None);
        assert_eq!(stream_channel(start), Some(Some("reject".into())));
        assert_eq!(stream_channel(b"\x1estream-start\x1fv=1\0"), Some(None));
        assert_eq!(stream_channel(b"\x1eentry\x1flen=1\0x\0"), Some(None));
        assert_eq!(stream_channel(b"plain text"), Some(None));
    }

    fn records(channel: Option<&str>, lines: &[&str]) -> Vec<u8> {
        let mut out = b"\x1estream-start\x1fv=1".to_vec();
        if let Some(c) = channel {
            out.extend(format!("\x1fchannel={c}").as_bytes());
        }
        out.push(0);
        for line in lines {
            out.extend(format!("\x1eentry\x1flen={}\0{line}\0", line.len()).as_bytes());
        }
        out
    }

    #[test]
    fn a_connection_writes_the_store_its_stream_start_names() {
        let etc = tempdir();
        let forest = tempdir();
        let units = etc.join(CONF_DIR).join(UNIT_DIR);
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(units.join("exim.service.conf"), "[reject]\n").unwrap();
        std::fs::write(units.join("plain.service.conf"), "").unwrap();
        std::fs::write(units.join("loose.service.conf"), "FALLBACK=rest\n[rest]\n").unwrap();
        let who = Arc::new(Mutex::new(String::new()));
        let s = server(&etc, &forest, Arc::clone(&who));
        let exists = |store: &str| {
            crate::format::rings_path(&forest.join(store), &format!("{store}.log")).exists()
        };

        connect(&s, &who, "exim.service", &records(None, &["main"]));
        connect(&s, &who, "exim.service", &records(Some("reject"), &["r"]));
        assert!(s.refused.lock().unwrap().is_empty());
        assert!(exists("exim") && exists("exim-reject"));

        connect(&s, &who, "exim.service", &records(Some("nope"), &["x"]));
        connect(&s, &who, "exim.service", &records(Some("a:b"), &["x"]));
        {
            let refused = s.refused.lock().unwrap();
            for key in ["nope", "a:b"] {
                let key = format!("exim.service channel {key}");
                assert!(refused.contains(&key), "{key} in {refused:?}");
            }
        }
        assert!(!exists("exim-nope"));

        connect(&s, &who, "plain.service", b"a line of text\n");
        assert!(s.refused.lock().unwrap().contains("plain.service"));
        assert!(!exists("plain"));

        connect(&s, &who, "loose.service", &records(Some("new"), &["x"]));
        assert!(exists("loose-rest"));
        s.close_all();
        let _ = std::fs::remove_dir_all(&etc);
        let _ = std::fs::remove_dir_all(&forest);
    }

    fn tempdir() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "timberfs-socket-intake-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
