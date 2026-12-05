//! The follower registry as a store's WRITER reads it: where it lives,
//! what a declaration says, and what retaining followers hold back from
//! retention. Running and managing followers is `follower`.
//!
//! A library writer needs this much of the registry, so nothing here may
//! depend on the intakes, the shipper or the CLI commands.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde_json::{Map, Value};

use crate::cursor::{self, Cursor};

/// Where the registry lives. One directory per host, holding one
/// directory per follower.
pub const DEFAULT_REGISTRY: &str = "/var/lib/timberfs/followers";

/// Replaces the registry path wholesale — the same idiom as
/// TIMBERFS_FORESTS: a test/one-off override that keeps this a pure
/// function of the environment with no clap plumbing, and lets a
/// follower run as a user who owns no /var/lib.
pub const REGISTRY_ENV: &str = "TIMBERFS_FOLLOWERS";

const DECL_FILE: &str = "follower.json";
const CURSOR_FILE: &str = "cursor.json";
/// A selection's places, one per store it has read. Separate from
/// `cursor.json` rather than a new shape inside it: the two are different
/// documents, and a reader must never mistake a single-store cursor for
/// an empty set of positions, which would read as "nothing consumed" and
/// re-ship every store.
const POSITIONS_FILE: &str = "positions.json";
const LOCK_FILE: &str = "follower.lock";

pub fn registry_dir() -> PathBuf {
    match std::env::var_os(REGISTRY_ENV) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(DEFAULT_REGISTRY),
    }
}

pub fn follower_dir(reg: &Path, name: &str) -> PathBuf {
    reg.join(name)
}

pub fn decl_path(reg: &Path, name: &str) -> PathBuf {
    follower_dir(reg, name).join(DECL_FILE)
}

pub fn positions_path(reg: &Path, name: &str) -> PathBuf {
    follower_dir(reg, name).join(POSITIONS_FILE)
}

pub fn cursor_path(reg: &Path, name: &str) -> PathBuf {
    follower_dir(reg, name).join(CURSOR_FILE)
}

pub fn lock_path(reg: &Path, name: &str) -> PathBuf {
    follower_dir(reg, name).join(LOCK_FILE)
}

/// A follower name is a directory name AND a systemd instance AND a
/// command-line argument, so it is validated once, here, against all
/// three. Rejected rather than escaped: `systemd-escape` would make the
/// name in `systemctl status` differ from the name the operator typed,
/// which is the whole reason this is not a UUID.
pub fn validate_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        bail!("a follower needs a name");
    }
    if name.len() > 64 {
        bail!("follower name {name:?} is too long (64 characters at most)");
    }
    if name == "." || name == ".." {
        bail!("{name:?} is not a name");
    }
    if name.starts_with('-') {
        bail!("follower name {name:?} may not start with `-` (it would read as a flag)");
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    {
        bail!(
            "follower name {name:?} contains {bad:?} — names are [A-Za-z0-9_.-], so that they \
             need no systemd-escape and read the same in `systemctl status` as here"
        );
    }
    Ok(())
}

/// Where a store this follower has never read is picked up.
///
/// It decides one thing and only for a store with no recorded position:
/// once there is one, that is where reading resumes and this has no say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FollowFrom {
    /// The oldest byte the store still holds: everything it has.
    Begin,
    /// The next byte written. What an operator means by "start now" —
    /// and a POSITION rather than a clock, because a clock is what
    /// broke a tail once already.
    End,
    /// `Begin` for a store younger than this follower, `End` for one
    /// older.
    ///
    /// The default, and the reason is the case the other two each get
    /// wrong. `End` silently skips the seconds between a store's
    /// creation and the poll that first sees it — which on a host with
    /// an auto-creating intake can be a short-lived container's ENTIRE
    /// log. `Begin` floods when an old store is relabelled into the
    /// selection, dumping a month at the destination. This ships a store
    /// born under this follower's watch whole, and one that predates it
    /// from now on.
    ///
    /// ⚠ A heuristic, and it says so: a store's `created` is when its
    /// manifest was first written, so one whose manifest was lost and
    /// recovered reads as young. The failure is shipping more than
    /// needed, which is the safe direction.
    #[default]
    Discovery,
}

impl FollowFrom {
    pub fn as_str(&self) -> &'static str {
        match self {
            FollowFrom::Begin => "begin",
            FollowFrom::End => "end",
            FollowFrom::Discovery => "discovery",
        }
    }

    pub fn parse(s: &str) -> anyhow::Result<FollowFrom> {
        match s {
            "begin" => Ok(FollowFrom::Begin),
            "end" => Ok(FollowFrom::End),
            "discovery" => Ok(FollowFrom::Discovery),
            other => anyhow::bail!("--follow-from {other:?} is not one of begin, end, discovery"),
        }
    }
}

/// What to say about a declaration that names a TYPE, or nothing.
///
/// Nothing is migrated. A type named a destination shape and implied
/// that a new destination meant a new binary in this tree; a command
/// says the truth, which is that a destination is a program. Turning
/// `type: otlp` into `timber-otlp --endpoint …` was tried and is worse
/// than refusing: that program was rewritten by the same change, so an
/// upgraded host would have got a declaration that HANGS until the
/// hello times out. An error naming the one command that fixes it is
/// the better failure.
fn no_command(at: &Path, kind: &str) -> anyhow::Error {
    let what = match kind {
        "" => "declares no \"command\"".to_string(),
        other => format!("declares `type: {other}`, which no longer means anything"),
    };
    anyhow::anyhow!(
        "{} {what}. A follower is fed a PROGRAM, and that program says how far to move each \
         store's position — so give it one:\n  \
         timberfs follower update <name> -- timber-otlp --endpoint http://collector:4318",
        at.display()
    )
}

/// A follower's declaration: the operator's half of the pair. Unknown
/// keys are PRESERVED across an `update`, like a `.bark` — a declaration
/// is a label, not a schema, and a key this version does not know may be
/// one the next does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// The registry directory name, which is authoritative. Written into
    /// the file too, so a human reading it alone knows whose it is — and
    /// so a copied directory can be caught.
    pub name: String,
    /// WHICH stores this follows, as a selector — the same predicate
    /// `list --select` and the query document take.
    ///
    /// One store is the one-term case `id=<its id>`, which is what
    /// `--store` writes: a follower has always recorded its store by
    /// IDENTITY and `create` has always refused a path-anchored one, so
    /// every declaration ever written is expressible here and a legacy
    /// `store` member migrates to exactly the store it named.
    pub select: String,
    /// Does this follower hold the store's head back? Declared, so it
    /// cannot be acquired by leaving a file somewhere.
    pub retaining: bool,
    /// The CONSUMER: a program and its arguments, fed the records and
    /// asked how far to move the positions.
    ///
    /// A list, so nothing makes a quoting round trip on the way to it —
    /// the same reason a timbersh target's `cmd` is one. Recorded
    /// verbatim and never inspected: what is not ours to interpret is
    /// passed on unread, and a create-time check of it could not be
    /// enforced later anyway (see docs/plans/consumer-protocol.md).
    ///
    /// ⚠ This replaced `type` + `endpoint` + `args`. A TYPE per
    /// destination reads as a taxonomy that grows one entry per protocol
    /// and implies the answer to "mine is not listed" is a new binary in
    /// this tree; a command says the truth, which is that a destination
    /// is a program and timberfs does not need to know which. An older
    /// declaration's `type` and `endpoint` migrate to the command they
    /// were shorthand for.
    pub command: Vec<String>,
    /// Where a store this follower has never read is picked up.
    ///
    /// `None` means take the default, which DEPENDS on `retaining` — so
    /// it is derived rather than stored: turning retaining on later must
    /// change this with it, and a value written at create time would
    /// silently keep the old answer.
    pub follow_from: Option<FollowFrom>,
    /// Extra directories to sweep BESIDE the configured forests.
    ///
    /// ⚠ A place to LOOK, never an address. The selection is still what
    /// decides which store, so a store that moves inside a swept
    /// directory is still found and one that moves out of it is still
    /// found through its forest — nothing here is dereferenced.
    ///
    /// It exists because a store need not be in a forest: a backing
    /// directory under a mount is the normal shape, and
    /// `create --store <path>` there recorded an identity no sweep could
    /// reach, so the follower followed nothing forever while reporting
    /// that its store had not appeared YET.
    pub look_in: Vec<String>,
    pub created: String,
    /// Keys this version does not know, kept so an `update` cannot eat
    /// them.
    pub extra: Map<String, Value>,
}

impl Declaration {
    /// The policy in force. `retaining` implies `begin`: it promises
    /// that data is not lost until this follower has it, so skipping a
    /// backlog on the first read would contradict the declaration.
    pub fn picks_up(&self) -> FollowFrom {
        self.follow_from.unwrap_or(if self.retaining {
            FollowFrom::Begin
        } else {
            FollowFrom::Discovery
        })
    }

    /// The one store this follows, by identity, when it follows exactly
    /// one — the `id=<x>` case, which is every declaration `--store`
    /// wrote. `None` for a set, where nothing single can be resolved,
    /// named in an error, or given a legacy cursor.
    pub fn anchor(&self) -> Option<String> {
        crate::select::Selector::parse(&self.select)
            .ok()
            .and_then(|s| s.sole_id().map(str::to_string))
    }

    /// The selection, parsed. A declaration that cannot be parsed was
    /// refused at load, so this is infallible in practice and still
    /// returns the error rather than panicking on a hand-edit race.
    pub fn selector(&self) -> anyhow::Result<crate::select::Selector> {
        crate::select::Selector::parse(&self.select)
    }

    /// Read the declaration of `name`. A missing or unreadable one is an
    /// error, never a default: a follower with no declaration is not a
    /// follower whose retention interest is "nothing", it is a registry
    /// that cannot be trusted to answer at all.
    pub fn load(reg: &Path, name: &str) -> anyhow::Result<Declaration> {
        let path = decl_path(reg, name);
        let text = fs::read_to_string(&path).with_context(|| {
            format!(
                "reading {} (is there a follower named {name}? `timberfs follower list`)",
                path.display()
            )
        })?;
        let mut map: Map<String, Value> = match serde_json::from_str(&text) {
            Ok(Value::Object(m)) => m,
            _ => bail!("{} is not a JSON object", path.display()),
        };
        let take_str = |m: &mut Map<String, Value>, k: &str| -> Option<String> {
            m.remove(k).and_then(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
        };
        let declared_name = take_str(&mut map, "name");
        // A name disagreeing with the directory means the directory was
        // COPIED, and two followers sharing one position is precisely the
        // collision registration exists to prevent — one would advance
        // past data the other never sent. Refuse rather than pick.
        if let Some(declared) = &declared_name {
            if declared != name {
                bail!(
                    "{} declares the name {declared:?} but sits in {name:?} — a copied registry \
                     directory, and two followers sharing one position is the collision a \
                     registry exists to prevent. Fix the name, or remove the copy",
                    path.display()
                );
            }
        }
        // The legacy member named ONE store by identity, so it is the
        // one-term selector for that store. Read, never rewritten: a
        // declaration says which stores it follows in one place.
        let legacy = take_str(&mut map, "store").unwrap_or_default();
        let select = match take_str(&mut map, "select") {
            // Not defaulted. An absent selection is a declaration that
            // does not say what it follows; `[]` is one that says «every
            // store», and the two must never be one value.
            Some(s) if !s.trim().is_empty() => s,
            _ if !legacy.is_empty() => format!("[id={legacy}]"),
            _ => bail!(
                "{} names no \"select\" — a follower follows the stores a predicate matches. \
                 One store is `[id=<its id>]`; every store is `[]`, which is a thing to have \
                 written rather than a member to leave out",
                path.display()
            ),
        };
        let select = crate::select::canonical(&select)
            .with_context(|| format!("{}: \"select\"", path.display()))?;
        let retaining = map
            .remove("retaining")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let strings = |m: &mut Map<String, Value>, k: &str| -> anyhow::Result<Vec<String>> {
            match m.remove(k) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items
                    .into_iter()
                    .map(|v| match v {
                        Value::String(s) => Ok(s),
                        other => bail!("{k:?} holds {other}, which is not a string"),
                    })
                    .collect(),
                Some(other) => bail!("{k:?} must be an array, got {other}"),
            }
        };
        let command =
            strings(&mut map, "command").with_context(|| format!("in {}", path.display()))?;
        // Taken out rather than left in `extra`, so an `update` does
        // not carry them forward: a `type`, an `endpoint`, a `path` and
        // an `args` are what a command replaced, and keeping them would
        // leave a declaration describing two arrangements at once.
        let _ = strings(&mut map, "args");
        let legacy_type = take_str(&mut map, "type").unwrap_or_default();
        let _ = take_str(&mut map, "endpoint");
        let _ = take_str(&mut map, "path");
        if command.is_empty() {
            return Err(no_command(&path, &legacy_type));
        }
        let follow_from = match take_str(&mut map, "follow_from") {
            Some(v) => Some(
                FollowFrom::parse(&v)
                    .with_context(|| format!("{}: \"follow_from\"", path.display()))?,
            ),
            None => None,
        };
        Ok(Declaration {
            name: name.to_string(),
            select,
            retaining,
            command,
            follow_from,
            look_in: strings(&mut map, "look_in")?,
            created: take_str(&mut map, "created").unwrap_or_default(),
            extra: map,
        })
    }

    #[doc(hidden)]
    pub fn to_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("name".into(), Value::String(self.name.clone()));
        map.insert("select".into(), Value::String(self.select.clone()));
        map.insert("retaining".into(), Value::Bool(self.retaining));
        map.insert(
            "command".into(),
            Value::Array(
                self.command
                    .iter()
                    .map(|a| Value::String(a.clone()))
                    .collect(),
            ),
        );
        if let Some(from) = self.follow_from {
            map.insert(
                "follow_from".into(),
                Value::String(from.as_str().to_string()),
            );
        }
        if !self.look_in.is_empty() {
            map.insert(
                "look_in".into(),
                Value::Array(
                    self.look_in
                        .iter()
                        .map(|d| Value::String(d.clone()))
                        .collect(),
                ),
            );
        }
        map.insert("created".into(), Value::String(self.created.clone()));
        for (k, v) in &self.extra {
            map.entry(k.clone()).or_insert_with(|| v.clone());
        }
        map
    }

    /// Atomic and durable, for the same reason a positions save is: a torn
    /// declaration after a crash is an unreadable registry, and an
    /// unreadable registry is a follower that cannot be started.
    pub fn save(&self, reg: &Path) -> anyhow::Result<()> {
        let dir = follower_dir(reg, &self.name);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = decl_path(reg, &self.name);
        let text = serde_json::to_string_pretty(&Value::Object(self.to_map()))? + "\n";
        let tmp = dir.join(format!("{DECL_FILE}.tmp"));
        {
            let mut f =
                fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path).with_context(|| format!("renaming into {}", path.display()))?;
        if let Ok(d) = fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// the interest axis
// ---------------------------------------------------------------------------

/// What a store's RETAINING followers hold back, as a retention tick needs
/// it. Read from the registry alone: the caller is the store, so nothing
/// here resolves a store or reads a rings file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Interest {
    /// Chunks numbered strictly below this are consumed by EVERY retaining
    /// follower, and may be dropped.
    ///
    /// `None` means none may — and that is the value every fail-closed
    /// case lands on, together with the healthy-but-holding case of a
    /// follower that has never run. They are one value because they are
    /// one instruction: drop nothing by interest. Note what that does NOT
    /// mean — interest is additive, so age and size still apply, and a
    /// `None` here is a hold on this axis only, never a hold on the store.
    pub floor: Option<u64>,
    /// The retaining follower whose position IS the floor: the one to name
    /// when a size budget overrides it. `None` when no retaining follower
    /// was found at all, so there is nobody to name and no loss to record.
    pub holder: Option<String>,
    /// That follower's position — `None` when it has never run, and
    /// therefore holds everything.
    pub holder_at: Option<u64>,
    /// How many retaining followers were considered, for reporting.
    pub retaining: usize,
    /// True when the registry could not be read and the axis is holding
    /// everything as a consequence, rather than because nothing retains
    /// this store.
    ///
    /// ⚠ Both hold nothing back, so both were once reported as "nothing
    /// retains this store" — and an operator reading that while a
    /// corrupt declaration silently pinned every store on the host has
    /// been told the opposite of the truth.
    pub blind: bool,
}

impl Interest {
    /// How many head chunks may be dropped by interest alone — for a
    /// PREVIEW (`trim --dry-run`, `info`) computed outside a writer. The
    /// writer itself is handed `floor` and partitions its own chunks, so
    /// this is never the thing that decides a drop.
    pub fn droppable(&self, records: &[crate::format::ChunkRecord]) -> usize {
        match self.floor {
            Some(floor) => records.partition_point(|c| c.seq < floor),
            None => 0,
        }
    }
}

/// One retaining follower, as the interest axis sees it: what it covers,
/// and where it stands in each store it has read.
struct Retaining {
    name: String,
    selector: crate::select::Selector,
    /// Store identity -> the chunk it has consumed up to. A store with no
    /// entry has never been read by this follower, so it holds all of it
    /// — the same rule as a follower that has never run, applied per
    /// store, and the state a registry exists to be able to express.
    at: HashMap<String, Option<u64>>,
}

/// The interest axis for every store, from ONE read of the registry — for
/// a writer that then asks about each store it holds.
///
/// ⚠ Read afresh every tick, deliberately NOT gated on the registry
/// directory's mtime. That gate is the obvious optimisation and it is
/// wrong: a position save and an `update` are both a tmp+rename INSIDE
/// `followers/<name>/`, which leaves `followers/`'s own mtime untouched
/// (measured). So the gate would miss every position advance — the floor
/// would never move, and the axis would silently do nothing — and, worse,
/// it would miss an `update retaining=true`, leaving the store dropping
/// data a newly-retaining follower should be holding. That is the EARLY
/// direction, which the "dropping late is harmless" licence does not
/// cover. The scan it saves is one `read_dir` plus two small reads per
/// follower, page-cached, once per tick for all stores at once.
pub struct InterestIndex {
    /// Every retaining follower. `None` means fail closed for EVERY
    /// store: see `read`.
    ///
    /// Not grouped by store any more, because a selection cannot be: the
    /// question "which followers hold this store" is answered by matching
    /// each selector against the store, which is why the axis is now
    /// handed the store's fields rather than its anchor.
    retaining: Option<Vec<Retaining>>,
}

impl InterestIndex {
    /// Fail closed for every store, without reading anything — what a
    /// caller uses when it has no registry to consult.
    pub fn closed() -> InterestIndex {
        InterestIndex { retaining: None }
    }

    /// Read the registry.
    ///
    /// A declaration that cannot be read fails closed for ALL stores, not
    /// just its own: an unreadable declaration might have been a retaining
    /// follower of any store, and there is no way to know which. Harsh,
    /// and bounded by design — interest is additive, so age and size keep
    /// working and the only cost is dropping late, which is the harmless
    /// direction. It is also loud: `timberfs follower list` reports the
    /// same declaration as unreadable.
    pub fn read(reg: &Path) -> InterestIndex {
        let entries = match fs::read_dir(reg) {
            Ok(e) => e,
            // No registry at all: nothing is registered, so nothing is
            // held. Distinct from unreadable — this is a fact, not a gap.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return InterestIndex {
                    retaining: Some(Vec::new()),
                }
            }
            Err(_) => return InterestIndex::closed(),
        };
        let mut retaining: Vec<Retaining> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return InterestIndex::closed();
            };
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return InterestIndex::closed();
            };
            if validate_name(&name).is_err() {
                // Not a name a follower can have, so not a follower —
                // some other directory somebody put here.
                continue;
            }
            let decl = match Declaration::load(reg, &name) {
                Ok(d) => d,
                Err(_) => return InterestIndex::closed(),
            };
            if !decl.retaining {
                continue;
            }
            // A selector that will not parse might have covered any
            // store, so it fails closed for all of them — the same rule
            // as an unreadable declaration, for the same reason.
            let Ok(selector) = decl.selector() else {
                return InterestIndex::closed();
            };
            let Some(at) = positions_of(reg, &name, &decl) else {
                return InterestIndex::closed();
            };
            retaining.push(Retaining { name, selector, at });
        }
        InterestIndex {
            retaining: Some(retaining),
        }
    }

    /// What the store described by `fields` may drop by interest.
    /// `next_seq` is the number the store will give its NEXT chunk —
    /// everything it has ever written is below it.
    ///
    /// `fields` is what a selector matches on, handed IN: the caller is
    /// the store and has just read its own manifest for its retention
    /// policy, so the axis stays a function of what it is given.
    pub fn for_store(&self, fields: &Map<String, Value>, next_seq: u64) -> Interest {
        let Some(all) = &self.retaining else {
            return Interest {
                blind: true,
                ..Interest::default()
            };
        };
        // A store's identity is what a position is keyed by, so a store
        // that has none can hold nothing back — there is no position that
        // could name it. Such a pair is not a store (see `bark`).
        let id = fields.get("id").and_then(Value::as_str);
        let followers: Vec<(&String, Option<u64>)> = all
            .iter()
            .filter(|r| r.selector.matches(fields))
            .map(|r| {
                (
                    &r.name,
                    // No entry for this store: never read, holds all of
                    // it. Same for a store with no identity to look up.
                    id.and_then(|i| r.at.get(i).copied()).flatten(),
                )
            })
            .collect();
        if followers.is_empty() {
            // Nothing retains this store: the axis holds nothing, and
            // there is nobody to name in a loss record.
            return Interest::default();
        }
        let retaining = followers.len();
        // The minimum over the set, with two ways to be zero. A follower
        // that has never run holds everything, and one claiming a chunk
        // the store has never written is a wrong anchor or a hand-edit --
        // newly PROVABLE, where a future timestamp was indistinguishable
        // from clock skew. Both mean: drop nothing, and name that one.
        let mut floor: Option<u64> = None;
        for (name, at) in &followers {
            match at {
                None => {
                    return Interest {
                        floor: None,
                        holder: Some((*name).clone()),
                        holder_at: None,
                        retaining,
                        blind: false,
                    }
                }
                Some(seq) if *seq >= next_seq => {
                    return Interest {
                        floor: None,
                        holder: Some((*name).clone()),
                        holder_at: Some(*seq),
                        retaining,
                        blind: false,
                    }
                }
                Some(seq) => {
                    if floor.is_none_or(|f| *seq < f) {
                        floor = Some(*seq);
                    }
                }
            }
        }
        let holder = floor.and_then(|f| {
            followers
                .iter()
                .find(|(_, at)| *at == Some(f))
                .map(|(n, _)| (*n).clone())
        });
        Interest {
            floor,
            holder,
            holder_at: floor,
            retaining,
            blind: false,
        }
    }
}

/// Where one retaining follower stands in each store it has read:
/// identity -> the chunk consumed up to.
///
/// `positions.json` is a selection's places; a `cursor.json` is the one
/// store an older declaration named, so its position belongs to that
/// store. `None` means neither could be READ — which is not a position,
/// and the follower holds everything until it can be read again.
fn positions_of(
    reg: &Path,
    name: &str,
    decl: &Declaration,
) -> Option<HashMap<String, Option<u64>>> {
    let mut out = HashMap::new();
    let positions = positions_path(reg, name);
    if positions.exists() {
        let held = cursor::Positions::load(&positions).ok()?;
        for (id, at) in held.map(|p| p.at).unwrap_or_default() {
            out.insert(id, at.chunk);
        }
        return Some(out);
    }
    let cursor = match Cursor::load(&cursor_path(reg, name)) {
        Ok(c) => c,
        Err(_) => return None,
    };
    // No file at all is a follower that has never run: no entry for any
    // store, so it holds every store it covers. That is the state a
    // registry exists to express, and it is not a failure.
    if let (Some(c), Some(anchor)) = (cursor, decl.anchor()) {
        out.insert(anchor, c.seq);
    }
    Some(out)
}

/// The fields a store's followers are matched against. Derived, not
/// cached here: a label change is a manifest change, and callers pair
/// this with the retention policy, which is re-read on the same stat.
pub fn subject_of(dir: &Path, name: &str) -> Map<String, Value> {
    crate::select::selectable_of(dir, name)
}

/// The interest axis for ONE retention tick: the registry is read at most
/// once, and only if some store actually declares the axis — so a host
/// where nothing declares `retain_unconsumed` never touches it, and a
/// writer holding many stores reads it once rather than once per store.
#[derive(Default)]
pub struct TickInterest {
    #[doc(hidden)]
    pub index: Option<InterestIndex>,
}

impl TickInterest {
    /// What the store `anchor` may drop by interest on this tick.
    /// `next_seq` is the number its next chunk will get.
    pub fn floor(
        &mut self,
        policy: &crate::bark::Retention,
        fields: &Map<String, Value>,
        next_seq: u64,
    ) -> Interest {
        if !policy.unconsumed {
            return Interest::default();
        }
        self.index
            .get_or_insert_with(|| InterestIndex::read(&registry_dir()))
            .for_store(fields, next_seq)
    }
}

/// The exact loss, when a declared budget dropped chunks a retaining
/// follower had not read.
///
/// This is a REQUIREMENT rather than a nicety. With finite disk, bounded
/// loss is a choice already made — the alternative is blocking the
/// producer, which for telemetry is worse than losing an hour of access
/// logs — so what is owed is precise accounting at the moment it happens,
/// and the writer holds both halves of the comparison right there. The
/// shipper's GAP warning is the same fact inferred later, from the other
/// side; this one is exact.
///
/// `None` when nothing unconsumed was dropped (the healthy case) or when
/// no retaining follower was found (nothing to account to).
pub fn override_record(
    store: &str,
    policy: &crate::bark::Retention,
    stats: &crate::store::RotateStats,
    interest: &Interest,
) -> Option<String> {
    let holder = interest.holder.as_ref()?;
    let first = match interest.floor {
        // It held everything, so everything dropped was unread.
        None => stats.first_seq,
        // Chunks at or past the floor were dropped despite being unread.
        Some(floor) if stats.last_seq >= floor => floor.max(stats.first_seq),
        Some(_) => return None,
    };
    let budget = policy
        .max_comp_bytes
        .map(crate::format::human_bytes)
        .unwrap_or_else(|| "the size budget".to_string());
    let position = match interest.holder_at {
        Some(seq) => format!("at chunk {seq}"),
        None => "which has never run".to_string(),
    };
    Some(format!(
        "timberfs: {store}: retain_size ({budget}) reached with follower {holder} {position} — \
         dropped chunks {first}..{} it had not read",
        stats.last_seq
    ))
}
