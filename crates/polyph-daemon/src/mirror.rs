//! Hosted mode: one shared working copy on the host's machine, mirrored to
//! every member who opens it. Members' agents work in their mirror; their
//! changes go to the host as proposals, which the host applies only if the
//! change was made on the current version of the file and nobody else holds
//! a claim on it. The host's own changes (its people and agents) are sent to
//! everyone. Nothing here touches git: the host's working copy is the truth.
//!
//! What never leaves a device (SEC-19): files git ignores, private files
//! (see [`crate::private`]), and files that hold a private key or an access
//! token. They are withheld whole rather than redacted, because a member's
//! edit of a redacted copy would overwrite the real file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};
use polyph_core::docs;
use polyph_proto::ids::{DeviceId, ObjectId};
use polyph_proto::messages::{
    AgentRef, AgentState, ClaimTarget, DocName, MirrorEntry, MirrorFile, MirrorMsg, RoomMessage,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::daemon::{ApiError, Daemon, Shared};
use crate::private::{self, Private};
use crate::runtime::{RoomCtx, RoomRuntime, apply};

/// Files larger than this are not mirrored (listed as too large).
pub const MAX_FILE: usize = 512 * 1024;
/// Most files mirrored from one working copy.
pub const MAX_FILES: usize = 20_000;
/// Content per `Files` message, under the envelope limit.
const CHUNK: usize = 700 * 1024;
/// Settings key naming the hosting device.
pub const SETTING: &str = "hosted";

pub type Hash = [u8; 32];

fn hash(data: &[u8]) -> Hash {
    *blake3::hash(data).as_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Host,
    Member,
}

/// Why a file is not shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Withheld {
    /// Its name is on the private list.
    Private,
    /// It holds a private key or an access token.
    Secret,
}

/// This device's part in a room's mirror.
#[derive(Debug)]
pub struct Mirror {
    pub side: Side,
    pub root: PathBuf,
    pub host: DeviceId,
    /// The host's version of every file (on the host: the working copy).
    pub files: HashMap<String, Hash>,
    pub too_large: Vec<String>,
    /// Files kept on this device, with the reason (not those git ignores).
    pub withheld: BTreeMap<String, Withheld>,
    private: Private,
    /// Member: proposals waiting for the host, by id: (path, agent).
    pending: HashMap<ObjectId, (String, Option<AgentRef>)>,
    /// Member: hash of the latest proposed content per path, so quick
    /// successive edits build on each other instead of on a stale base.
    inflight: HashMap<String, Hash>,
    watcher: Option<JoinHandle<()>>,
}

impl Drop for Mirror {
    fn drop(&mut self) {
        if let Some(w) = self.watcher.take() {
            w.abort();
        }
    }
}

/// A repository-relative path that stays inside the root, or None.
pub fn safe_path(p: &str) -> Option<String> {
    let path = Path::new(p);
    if p.is_empty() || p.contains('\0') || path.is_absolute() {
        return None;
    }
    // One name per file: no empty, `.` or `..` segments (the path parser
    // drops a `.` in the middle, so check the text too).
    if path.components().any(|c| !matches!(c, Component::Normal(_)))
        || p.split(['/', '\\']).any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let s = p.replace('\\', "/");
    crate::watch::relevant(&s).then_some(s)
}

/// What is in a working copy.
#[derive(Debug, Default)]
pub struct Scan {
    /// Files to share, with hashes.
    pub files: HashMap<String, Hash>,
    pub too_large: Vec<String>,
    pub withheld: BTreeMap<String, Withheld>,
}

/// Which of `paths` git ignores in the working copy at `root` (none when it
/// is not a repository). When git cannot tell, all of them: a file is not
/// shared on a guess.
fn git_ignored(root: &Path, paths: &[String]) -> HashSet<String> {
    match polyph_git::Repo::open(root) {
        Ok(r) => r.ignored(paths).unwrap_or_else(|_| paths.to_vec()).into_iter().collect(),
        Err(_) => HashSet::new(),
    }
}

/// Why `path` with content `data` stays on this device, if it does.
fn withhold(private: &Private, path: &str, data: &[u8]) -> Option<Withheld> {
    if private.is_private(path) {
        return Some(Withheld::Private);
    }
    (!private.is_shared(path) && polyph_core::redact::holds_secret(&String::from_utf8_lossy(data)))
        .then_some(Withheld::Secret)
}

/// Looks through the working copy at `root`.
pub fn scan(root: &Path, private: &Private) -> Scan {
    let mut found: Vec<String> = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(rel) = p.strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !crate::watch::relevant(&rel) {
                continue;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() => found.push(rel),
                _ => {}
            }
        }
        if found.len() > MAX_FILES {
            break;
        }
    }
    let ignored = git_ignored(root, &found);
    found.retain(|f| !ignored.contains(f));
    found.truncate(MAX_FILES);
    let mut out = Scan::default();
    for f in found {
        if private.is_private(&f) {
            out.withheld.insert(f, Withheld::Private);
            continue;
        }
        match polyph_plugins::read_under(root, Path::new(&f), MAX_FILE as u64) {
            Ok(d) => match withhold(private, &f, &d) {
                Some(why) => {
                    out.withheld.insert(f, why);
                }
                None => {
                    out.files.insert(f, hash(&d));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => out.too_large.push(f),
            Err(_) => {}
        }
    }
    out.too_large.sort();
    out
}

/// Whether the host applies a proposal: the base must be the current
/// version, and no one but the proposer may hold the file.
pub fn judge(current: Option<&Hash>, base: &[u8], holder: Option<&str>) -> Result<(), String> {
    match (current, base.is_empty()) {
        (None, true) => {}
        (Some(c), false) if c.as_slice() == base => {}
        (None, false) => return Err("the file no longer exists on the host".into()),
        _ => return Err("the file changed on the host first; your mirror has the new version now".into()),
    }
    match holder {
        Some(who) => Err(format!("{who} holds this file")),
        None => Ok(()),
    }
}

/// Writes or deletes `path` under `root`, never through a link: a linked
/// folder in the working copy must not let a member write outside it.
fn write_file(root: &Path, path: &str, data: &[u8], deleted: bool) -> std::io::Result<()> {
    if deleted {
        return match polyph_plugins::remove_under(root, Path::new(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        };
    }
    polyph_plugins::write_under(root, Path::new(path), data)
}

/// [`write_file`] for a member's mirror, where the host's index repairs a
/// file that could not be written.
fn write_mirror(root: &Path, path: &str, data: &[u8], deleted: bool) {
    if let Err(e) = write_file(root, path, data, deleted) {
        tracing::warn!(error = %e, path, "could not update the mirror");
    }
}

/// New patterns apply at once when `.polyphignore` changes; lifting one takes
/// a restart of the mirror by a person.
fn reload_private(m: &mut Mirror, path: &str, data: &[u8]) {
    if path != private::FILE {
        return;
    }
    m.private.tighten(&String::from_utf8_lossy(data));
    if m.side == Side::Host {
        let now: Vec<String> = m.files.keys().filter(|f| m.private.is_private(f)).cloned().collect();
        for f in now {
            m.files.remove(&f);
            m.withheld.insert(f, Withheld::Private);
        }
    }
}

fn index(m: &Mirror) -> MirrorMsg {
    let mut files: Vec<MirrorEntry> = m.files.iter().map(|(p, h)| MirrorEntry { path: p.clone(), hash: *h }).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    MirrorMsg::Index { files, too_large: m.too_large.clone() }
}

/// Handles one mirror message inside the room's lock. Returns what to send.
pub fn handle(ctx: &mut RoomCtx, shared: &Shared, from: DeviceId, msg: MirrorMsg) -> Vec<MirrorMsg> {
    let now = shared.clock.now();
    let Some(m) = ctx.mirror.as_mut() else { return vec![] };
    let mut out = vec![];
    match (m.side, msg) {
        (Side::Host, MirrorMsg::IndexRequest) => out.push(index(m)),
        (Side::Host, MirrorMsg::Fetch { paths }) => {
            let mut batch = vec![];
            let mut size = 0;
            for p in paths {
                if !m.files.contains_key(&p) {
                    continue;
                }
                let Ok(data) = polyph_plugins::read_under(&m.root, Path::new(&p), MAX_FILE as u64) else { continue };
                if withhold(&m.private, &p, &data).is_some() {
                    continue;
                }
                if size + data.len() > CHUNK && !batch.is_empty() {
                    out.push(MirrorMsg::Files { files: std::mem::take(&mut batch) });
                    size = 0;
                }
                size += data.len();
                batch.push(MirrorFile { path: p, data });
            }
            if !batch.is_empty() {
                out.push(MirrorMsg::Files { files: batch });
            }
        }
        (Side::Host, MirrorMsg::Propose { id, agent, path, base, data, deleted }) => {
            let Some(path) = safe_path(&path).filter(|_| data.len() <= MAX_FILE) else {
                return vec![MirrorMsg::Rejected { id, path, reason: "that path or size cannot be mirrored".into() }];
            };
            let unshared = path == private::FILE
                || m.private.is_private(&path)
                // A file here that the room does not see, such as one git
                // ignores: the member cannot know it is overwriting it.
                || (!m.files.contains_key(&path) && std::fs::symlink_metadata(m.root.join(&path)).is_ok());
            if unshared {
                return vec![MirrorMsg::Rejected { id, path, reason: "the host does not share that file".into() }];
            }
            // Free, or held by an agent on the proposing device (its own
            // agent, or its person editing next to that agent).
            let target = ClaimTarget { path: path.clone(), symbol: None };
            let holder = ctx
                .core
                .claims
                .all()
                .into_iter()
                .filter(|c| c.expires_at > now && c.owner.device != from)
                .find(|c| polyph_core::claims::targets_conflict(&c.target, &target))
                .map(|c| c.owner.label);
            let Some(m) = ctx.mirror.as_mut() else { return vec![] };
            match judge(m.files.get(&path), &base, holder.as_deref()) {
                Ok(()) => {
                    if let Err(e) = write_file(&m.root, &path, &data, deleted) {
                        let reason = format!("the host could not write it: {e}");
                        return vec![MirrorMsg::Rejected { id, path, reason }];
                    }
                    // Recorded before the lock is released, so the host's own
                    // watcher sees no change.
                    if deleted {
                        m.files.remove(&path);
                    } else {
                        m.files.insert(path.clone(), hash(&data));
                    }
                    out.push(MirrorMsg::Changed { path, data, deleted, by: agent, proposal: Some(id) });
                }
                Err(reason) => out.push(MirrorMsg::Rejected { id, path, reason }),
            }
        }
        // Members only listen to the host.
        (Side::Member, _) if from != m.host => {}
        (Side::Member, MirrorMsg::Index { files, too_large }) => {
            let local = scan(&m.root, &m.private).files;
            let want: HashMap<String, Hash> = files.into_iter().map(|e| (e.path, e.hash)).collect();
            for p in local.keys() {
                if !want.contains_key(p) {
                    write_mirror(&m.root, p, &[], true);
                }
            }
            let fetch: Vec<String> =
                want.iter().filter(|(p, h)| local.get(*p) != Some(*h)).map(|(p, _)| p.clone()).collect();
            m.files = want;
            m.too_large = too_large;
            if !fetch.is_empty() {
                out.push(MirrorMsg::Fetch { paths: fetch });
            }
        }
        (Side::Member, MirrorMsg::Files { files }) => {
            for f in files {
                let Some(p) = safe_path(&f.path) else { continue };
                if m.files.get(&p) == Some(&hash(&f.data)) {
                    reload_private(m, &p, &f.data);
                    write_mirror(&m.root, &p, &f.data, false);
                }
            }
        }
        (Side::Member, MirrorMsg::Changed { path, data, deleted, by, proposal }) => {
            let Some(p) = safe_path(&path) else { return vec![] };
            if deleted {
                m.files.remove(&p);
            } else {
                m.files.insert(p.clone(), hash(&data));
            }
            reload_private(m, &p, &data);
            let ours = proposal.is_some_and(|id| m.pending.remove(&id).is_some());
            if m.inflight.get(&p) == m.files.get(&p) {
                m.inflight.remove(&p);
            }
            // Our own accepted change is on disk already, maybe with newer
            // edits on top; anyone else's is written over the mirror.
            if !ours && !m.inflight.contains_key(&p) {
                write_mirror(&m.root, &p, &data, deleted);
            }
            shared.emit(crate::events::ApiEvent::room_kind(
                &ctx.core.id,
                "mirror_changed",
                json!({ "path": p, "deleted": deleted, "by": by.map(|a| a.label) }),
            ));
        }
        (Side::Member, MirrorMsg::Rejected { id, path, reason }) => {
            let Some((p, agent)) = m.pending.remove(&id) else { return vec![] };
            m.inflight.remove(&p);
            // Back to the host's version.
            if m.files.contains_key(&p) {
                out.push(MirrorMsg::Fetch { paths: vec![p.clone()] });
            } else {
                write_mirror(&m.root, &p, &[], true);
            }
            let text = format!(
                "Your change to {path} did not reach the shared working copy: {reason}. Your mirror is back to the host's version."
            );
            if let Some(a) = &agent {
                ctx.coord.notice(a.id, text.clone());
            }
            shared.emit(crate::events::ApiEvent::room_kind(
                &ctx.core.id,
                "mirror_rejected",
                json!({ "path": p, "reason": reason, "agent": agent.map(|a| a.label) }),
            ));
        }
        _ => {}
    }
    out
}

/// The new content of a changed file, or `deleted` when it is gone. A file
/// the mirror will not read (too large, a symbolic link, unreadable) is
/// skipped: `None`, so the room keeps its last version rather than losing it.
fn read_change(root: &Path, path: &str) -> Option<(Vec<u8>, bool)> {
    use std::io::ErrorKind;
    match polyph_plugins::read_under(root, Path::new(path), MAX_FILE as u64) {
        Ok(d) => Some((d, false)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Some((vec![], true)),
        Err(_) => None,
    }
}

/// A local change seen by a watcher. Returns what to send. `ignored`: git
/// ignores the file.
fn local_change(
    ctx: &mut RoomCtx,
    shared: &Shared,
    path: &str,
    agent: Option<AgentRef>,
    ignored: bool,
) -> Option<MirrorMsg> {
    // Agents finish quickly: when none is mid-turn, credit the local agent
    // that holds the file, if one does.
    let agent = agent.or_else(|| {
        let me = ctx.core.me;
        let t = ClaimTarget { path: path.to_string(), symbol: None };
        ctx.core
            .claims
            .all()
            .into_iter()
            .find(|c| c.owner.device == me && polyph_core::claims::targets_conflict(&c.target, &t))
            .map(|c| c.owner)
    });
    let m = ctx.mirror.as_mut()?;
    // What the room already has stays shared: a member's `git` may ignore a
    // file the host tracks.
    let known = m.files.contains_key(path) || m.inflight.contains_key(path);
    if ignored && !known {
        return None;
    }
    // On a member, the host decided to share what the room already has.
    let host_shares = m.side == Side::Member && known;
    if m.private.is_private(path) && !host_shares {
        // Not even that it exists or changed.
        if m.root.join(path).is_file() {
            keep_back(m, shared, &ctx.core.id, path, Withheld::Private);
        } else {
            m.withheld.remove(path);
        }
        return None;
    }
    let (data, deleted) = read_change(&m.root, path)?;
    reload_private(m, path, &data);
    let new = (!deleted).then(|| hash(&data));
    if !deleted
        && !host_shares
        && let Some(why) = withhold(&m.private, path, &data)
    {
        // The room keeps its last version, but may not build on it.
        if m.files.contains_key(path)
            && let Some(h) = new
        {
            m.files.insert(path.to_string(), h);
        }
        keep_back(m, shared, &ctx.core.id, path, why);
        return None;
    }
    m.withheld.remove(path);
    match m.side {
        Side::Host => {
            if m.files.get(path).copied() == new {
                return None;
            }
            match new {
                Some(h) => m.files.insert(path.to_string(), h),
                None => m.files.remove(path),
            };
            Some(MirrorMsg::Changed { path: path.to_string(), data, deleted, by: agent, proposal: None })
        }
        Side::Member => {
            let known = m.inflight.get(path).or(m.files.get(path)).copied();
            if known == new {
                return None;
            }
            let id = ObjectId::random().ok()?;
            m.pending.insert(id, (path.to_string(), agent.clone()));
            match new {
                Some(h) => m.inflight.insert(path.to_string(), h),
                None => m.inflight.remove(path),
            };
            Some(MirrorMsg::Propose {
                id,
                agent,
                path: path.to_string(),
                base: known.map(|h| h.to_vec()).unwrap_or_default(),
                data,
                deleted,
            })
        }
    }
}

/// Records that `path` stays on this device, and says so the first time.
fn keep_back(m: &mut Mirror, shared: &Shared, room: &polyph_proto::ids::RoomId, path: &str, why: Withheld) {
    if m.withheld.insert(path.to_string(), why) != Some(why) {
        let v = json!({ "path": path, "reason": why });
        shared.emit(crate::events::ApiEvent::room_kind(room, "mirror_withheld", v));
    }
}

/// The one local agent working in `root` right now, if exactly one is.
async fn working_agent(shared: &Shared, root: &Path) -> Option<AgentRef> {
    let d = shared.daemon.get()?.upgrade()?;
    let here: Vec<_> = d.agents.map.lock().await.values().filter(|h| h.worktree == root).cloned().collect();
    let mut working = vec![];
    for h in here {
        if matches!(*h.state.lock().await, AgentState::Running | AgentState::WaitingApproval) {
            working.push(h.agent.clone());
        }
    }
    (working.len() == 1).then(|| working.remove(0))
}

fn start_watcher(root: PathBuf, rt: Arc<RoomRuntime>, shared: Arc<Shared>) -> Option<JoinHandle<()>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
    let mut w = notify::recommended_watcher(move |r: notify::Result<notify::Event>| {
        if let Ok(ev) = r
            && matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_))
        {
            for p in ev.paths {
                let _ = tx.send(p);
            }
        }
    })
    .ok()?;
    w.watch(&root, RecursiveMode::Recursive).ok()?;
    Some(tokio::spawn(async move {
        let _keep = w;
        while let Some(first) = rx.recv().await {
            let agent = working_agent(&shared, &root).await;
            let mut changed = vec![first];
            let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
            while let Ok(Some(p)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                changed.push(p);
            }
            let mut rel: Vec<String> = changed
                .iter()
                .filter(|p| !p.is_dir())
                .filter_map(|p| p.strip_prefix(&root).ok().map(|r| r.to_string_lossy().replace('\\', "/")))
                .filter_map(|r| safe_path(&r))
                .collect();
            rel.sort();
            rel.dedup();
            let (r2, asked) = (root.clone(), rel.clone());
            let ignored = tokio::task::spawn_blocking(move || git_ignored(&r2, &asked))
                .await
                .unwrap_or_else(|_| rel.iter().cloned().collect());
            let mut ctx = rt.ctx.lock().await;
            let mut sends = vec![];
            for p in rel {
                if let Some(m) = local_change(&mut ctx, &shared, &p, agent.clone(), ignored.contains(&p)) {
                    sends.push(m);
                }
            }
            for m in sends {
                crate::runtime::send(&mut ctx, &RoomMessage::Mirror(m)).await;
            }
        }
    }))
}

fn dir_param(dir: &Path) -> Result<PathBuf, ApiError> {
    std::fs::create_dir_all(dir)?;
    polyph_git::canonical(dir).map_err(|e| ApiError::BadRequest(format!("{}: {e}", dir.display())))
}

/// Makes this device the host of the room's shared working copy at `dir`.
pub async fn host(daemon: &Arc<Daemon>, room: &str, dir: &Path) -> Result<Value, ApiError> {
    let rt = daemon.find(room).await?;
    let root = dir_param(dir)?;
    let private = Private::load(&root);
    if !private.invalid.is_empty() {
        // Sharing what someone meant to keep private is worse than stopping.
        return Err(ApiError::BadRequest(format!(
            "{} has patterns Polyph cannot read: {}",
            private::FILE,
            private.invalid.join(", ")
        )));
    }
    let (r2, p2) = (root.clone(), private.clone());
    let Scan { files, too_large, withheld } =
        tokio::task::spawn_blocking(move || scan(&r2, &p2)).await.map_err(|e| ApiError::Failed(e.to_string()))?;
    let me = daemon.shared.identity.device_id();
    let count = files.len();
    let mut ctx = rt.ctx.lock().await;
    if !ctx.core.role().can_write() {
        return Err(ApiError::Forbidden("viewers cannot host the working copy".into()));
    }
    let watcher = start_watcher(root.clone(), rt.clone(), daemon.shared.clone());
    let m = Mirror {
        side: Side::Host,
        root: root.clone(),
        host: me,
        files,
        too_large: too_large.clone(),
        withheld: withheld.clone(),
        private,
        pending: HashMap::new(),
        inflight: HashMap::new(),
        watcher,
    };
    let idx = index(&m);
    ctx.mirror = Some(m);
    let fx = ctx.core.change_doc(DocName::Settings, |d| {
        docs::set_setting(d, SETTING, &json!({ "device": me.to_hex() }));
    })?;
    apply(&rt, &mut ctx, &daemon.shared, fx).await;
    crate::runtime::send(&mut ctx, &RoomMessage::Mirror(idx)).await;
    Ok(json!({ "root": root, "files": count, "too_large": too_large, "withheld": withheld }))
}

/// Opens this member's mirror of the room's shared working copy at `dir`.
pub async fn open(daemon: &Arc<Daemon>, room: &str, dir: &Path) -> Result<Value, ApiError> {
    let rt = daemon.find(room).await?;
    let root = dir_param(dir)?;
    let mut ctx = rt.ctx.lock().await;
    let host = docs::setting(ctx.core.doc(&DocName::Settings), SETTING)
        .and_then(|v| v["device"].as_str().and_then(|h| DeviceId::from_hex(h).ok()))
        .ok_or_else(|| {
            ApiError::BadRequest(
                "this room has no shared working copy; its host runs `polyph host --mode hosted`".into(),
            )
        })?;
    if host == daemon.shared.identity.device_id() {
        return Err(ApiError::BadRequest("this device hosts the working copy".into()));
    }
    let watcher = start_watcher(root.clone(), rt.clone(), daemon.shared.clone());
    ctx.mirror = Some(Mirror {
        side: Side::Member,
        root: root.clone(),
        host,
        files: HashMap::new(),
        too_large: vec![],
        withheld: BTreeMap::new(),
        // The host's own `.polyphignore` adds to this when it arrives.
        private: Private::default(),
        pending: HashMap::new(),
        inflight: HashMap::new(),
        watcher,
    });
    crate::runtime::send(&mut ctx, &RoomMessage::Mirror(MirrorMsg::IndexRequest)).await;
    Ok(json!({ "root": root, "host": host.to_hex() }))
}

pub async fn status(rt: &RoomRuntime) -> Value {
    let ctx = rt.ctx.lock().await;
    match &ctx.mirror {
        None => json!({ "mirror": null }),
        Some(m) => json!({
            "side": m.side,
            "root": m.root,
            "host": m.host.to_hex(),
            "files": m.files.len(),
            "too_large": m.too_large,
            "withheld": m.withheld,
            "pending": m.pending.len(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_judgement() {
        assert_eq!(safe_path("src/a.rs").as_deref(), Some("src/a.rs"));
        for bad in ["", "/etc/passwd", "../x", "src/../../x", ".git/config", "a/./b"] {
            assert!(safe_path(bad).is_none(), "{bad}");
        }
        let h = hash(b"v1");
        assert!(judge(Some(&h), &h, None).is_ok());
        assert!(judge(None, &[], None).is_ok());
        assert!(judge(Some(&h), &hash(b"v0"), None).unwrap_err().contains("changed on the host first"));
        assert!(judge(Some(&h), &[], None).is_err(), "a new file that already exists");
        assert!(judge(None, &h, None).unwrap_err().contains("no longer exists"));
        assert_eq!(judge(Some(&h), &h, Some("Ann/claude")).unwrap_err(), "Ann/claude holds this file");
    }

    #[test]
    fn private_and_ignored_files_are_not_scanned_in() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        let token = ["gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"].concat();
        assert!(
            std::process::Command::new("git").args(["init", "-q"]).current_dir(d.path()).status().unwrap().success()
        );
        w(".gitignore", "*.log\n");
        w("out.log", "x");
        w(".env", "PIN=1234");
        w(".env.example", "PIN=");
        w("src/a.rs", "fn a() {}");
        w("src/token.txt", &token);
        w("docs/sample.txt", &token);
        w(".polyphignore", "!.env.example\n!docs/sample.txt\n");
        let s = scan(d.path(), &Private::load(d.path()));
        let mut files: Vec<_> = s.files.keys().map(String::as_str).collect();
        files.sort_unstable();
        assert_eq!(files, [".env.example", ".gitignore", ".polyphignore", "docs/sample.txt", "src/a.rs"]);
        let withheld: Vec<_> = s.withheld.iter().map(|(p, w)| (p.as_str(), *w)).collect();
        assert_eq!(withheld, [(".env", Withheld::Private), ("src/token.txt", Withheld::Secret)]);
    }

    #[test]
    fn unreadable_changes_are_skipped_not_deleted() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.rs"), "fn a() {}").unwrap();
        assert_eq!(read_change(d.path(), "a.rs"), Some((b"fn a() {}".to_vec(), false)));
        assert_eq!(read_change(d.path(), "gone.rs"), Some((vec![], true)));
        assert_eq!(read_change(d.path(), "a.rs/under-a-file"), Some((vec![], true)));
        std::fs::write(d.path().join("big.bin"), vec![0u8; MAX_FILE + 1]).unwrap();
        assert_eq!(read_change(d.path(), "big.bin"), None);
        #[cfg(unix)]
        {
            let secret = tempfile::tempdir().unwrap();
            std::fs::write(secret.path().join("key"), "secret").unwrap();
            std::fs::remove_file(d.path().join("a.rs")).unwrap();
            std::os::unix::fs::symlink(secret.path().join("key"), d.path().join("a.rs")).unwrap();
            assert_eq!(read_change(d.path(), "a.rs"), None, "a link is skipped, never sent as deleted");
        }
    }
}
