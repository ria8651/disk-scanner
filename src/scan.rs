//! Parallel directory walker.
//!
//! Speed here comes from threads, not from clever syscalls. Measured on macOS
//! 26: `getattrlistbulk` is only ~1.06x faster than `readdir + fstatat +
//! per-file getattrlist` for the same data. It is still the right call — one
//! code path, and it returns the CoW attributes `stat` cannot express — but
//! the win is parallelism, which measured 3.2x at 4 threads and flat beyond.

use crate::model::{Kind, NodeId, Sizes, State, Tree, NO_NODE, ROOT};
use crate::sys::attrlist::{BulkDir, Entry};
use crate::sys::{iopolicy, mounts};

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const DEDUPE_SHARDS: usize = 64;
const BULK_BUF: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct Options {
    /// Worker threads. Measured plateau is 4 on a 6P+2E machine.
    pub threads: usize,
    /// Kernel buffer handed to `getattrlistbulk`.
    pub buf_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Options {
            threads: n.clamp(2, 4),
            buf_size: BULK_BUF,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub dirs: u64,
    pub files: u64,
    pub physical: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub dirs: u64,
    pub files: u64,
    pub symlinks: u64,
    pub hardlink_aliases: u64,
    pub dataless: u64,
    pub compressed: u64,
    pub sparse: u64,
    pub clone_members: u64,
    pub denied_tcc: u64,
    pub denied_perm: u64,
    pub errors: u64,
    pub skipped_mounts: u64,
    pub elapsed: Duration,
}

/// One APFS clone family observed during the scan.
#[derive(Clone, Copy, Debug)]
pub struct Family {
    pub refcnt: u32,
    /// Members found inside this scan. When `seen == refcnt` the whole family
    /// is here, so deleting all of them would actually free `shared_bytes`.
    pub seen: u32,
    pub shared_bytes: u64,
}

pub struct ScanResult {
    pub tree: Tree,
    pub stats: Stats,
    pub root_path: PathBuf,
    /// Mounts deliberately not entered, with the reason.
    pub skipped: Vec<(PathBuf, &'static str)>,
    /// Clone families, keyed by `ATTR_CMNEXT_CLONEID`.
    pub families: HashMap<u64, Family>,
    /// Which clone family each clone member belongs to.
    ///
    /// A side table rather than a `Node` field on purpose: `Node` is already
    /// 96 bytes and size-guarded by a test, and clone members are a small
    /// minority of a whole-disk scan. Without this, `families` can be
    /// summarised globally but never attributed to a subtree or a selection,
    /// which is exactly what "what would deleting this actually free" needs.
    pub clone_of: HashMap<NodeId, u64>,
    /// For each multiply-linked inode, the node whose link carries its size.
    /// Only `refresh` reads it: a re-listing starts with no memory of links
    /// counted elsewhere, and without this would count a new link in full.
    pub linked: HashMap<u128, NodeId>,
    pub policies: iopolicy::Policies,
    /// `statfs`-reported used bytes for the root volume, for reconciliation.
    pub volume_used: u64,
    pub volume_total: u64,
    /// True when the scan root is a mount point. Reconciling a walked total
    /// against volume usage is only meaningful for a whole volume; for a
    /// subdirectory the comparison is nonsense.
    pub root_is_volume_root: bool,
    pub cancelled: bool,
    /// Folders re-listed in place since the walk (see `refresh`). Non-zero
    /// means clone and hardlink figures outside those folders may be stale.
    pub refreshes: u32,
    /// Arena slots no longer reachable from the root, left behind by
    /// refreshes. Reclaimed by `refresh::compact` once they dominate.
    pub garbage: usize,
    /// Folders a refresh learned are stale but could not re-list itself: a
    /// hardlink there took over an inode's size from a link that is gone,
    /// and only re-reading it gives the inode's current size.
    pub followups: Vec<PathBuf>,
}

// ---------------------------------------------------------------------------

struct Dedupe {
    shards: Vec<Mutex<HashSet<u128>>>,
}

impl Dedupe {
    fn new() -> Self {
        Dedupe {
            shards: (0..DEDUPE_SHARDS)
                .map(|_| Mutex::new(HashSet::with_capacity(4096)))
                .collect(),
        }
    }
    /// True if this (volume, inode) pair had not been seen before.
    fn claim(&self, fsid: i64, fileid: u64) -> bool {
        let key = link_key(fsid, fileid);
        let s = (fileid as usize) & (DEDUPE_SHARDS - 1);
        self.shards[s].lock().unwrap().insert(key)
    }
}

/// One inode's identity across the whole machine: (volume, file id).
pub(crate) fn link_key(fsid: i64, fileid: u64) -> u128 {
    ((fsid as u64 as u128) << 64) | fileid as u128
}

struct Families {
    shards: Vec<Mutex<HashMap<u64, Family>>>,
}

impl Families {
    fn new() -> Self {
        Families {
            shards: (0..DEDUPE_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
        }
    }
    fn record(&self, cloneid: u64, refcnt: u32, shared: u64) {
        let s = (cloneid as usize) & (DEDUPE_SHARDS - 1);
        let mut g = self.shards[s].lock().unwrap();
        let e = g.entry(cloneid).or_insert(Family {
            refcnt: refcnt.max(1),
            seen: 0,
            shared_bytes: 0,
        });
        e.seen += 1;
        e.refcnt = e.refcnt.max(refcnt);
        // Members of a family can diverge; keep the largest observed share.
        e.shared_bytes = e.shared_bytes.max(shared);
    }
    fn drain(self) -> HashMap<u64, Family> {
        let mut out = HashMap::new();
        for s in self.shards {
            out.extend(s.into_inner().unwrap());
        }
        out
    }
}

/// A directory waiting to be expanded. The path is carried rather than
/// rebuilt from the tree, so workers never lock the arena just to walk up.
struct Task {
    id: NodeId,
    path: PathBuf,
}

#[derive(Default)]
struct Queue {
    stack: Vec<Task>,
    active: usize,
    quit: bool,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
    tree: Mutex<Tree>,
    dedupe: Dedupe,
    families: Families,
    clone_of: Mutex<HashMap<NodeId, u64>>,
    stats: Mutex<Stats>,
    volume: VolumeScope,
    /// Root entries to list but not enter, by name and `Node::ino`: a refresh
    /// already holds their subtrees, and re-walking them is exactly the cost
    /// it avoids. A same-named folder with another inode is a different
    /// folder, and is walked.
    keep: HashMap<Vec<u8>, u32>,
    linked: Mutex<HashMap<u128, NodeId>>,
    opts: Options,
    cancel: Arc<AtomicBool>,
    p_dirs: AtomicU64,
    p_files: AtomicU64,
    p_bytes: AtomicU64,
}

/// Join without producing `"//name"` when the parent is `/`.
fn join(parent: &Path, name: &[u8]) -> PathBuf {
    let mut v = parent.as_os_str().as_bytes().to_vec();
    if !v.ends_with(b"/") {
        v.push(b'/');
    }
    v.extend_from_slice(name);
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(v))
}

fn sizes_of(e: &Entry) -> Sizes {
    let physical = e.alloc_size;
    let exclusive = e.private_size.min(physical);
    let shared = physical.saturating_sub(exclusive);
    // Verified discriminator: a snapshot-pinned file reports no EF_MAY_SHARE
    // and refcnt <= 1, while a real clone reports EF_MAY_SHARE and refcnt > 1.
    let (shared_clones, shared_snapshot) = if e.shares_with_clones() {
        (shared, 0)
    } else {
        (0, shared)
    };
    Sizes {
        logical: e.data_length,
        physical,
        exclusive,
        shared_clones,
        shared_snapshot,
        sparse_saving: if e.is_sparse() {
            e.data_length.saturating_sub(physical)
        } else {
            0
        },
    }
}

fn err_state(errno: i32) -> State {
    match errno {
        libc::EPERM => State::DeniedTcc,
        libc::EACCES => State::DeniedPerm,
        _ => State::Error,
    }
}

/// Open a directory without following symlinks and without triggering mounts.
fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

struct VolumeScope {
    root_dev: libc::dev_t,
    // Other mounts of the same device (notably Data) are already reachable
    // through firmlinks. Keep their mount points out of the walk.
    group_mounts: HashSet<PathBuf>,
    skipped: Vec<(PathBuf, &'static str)>,
}

impl VolumeScope {
    fn new(root: &Path, root_dev: libc::dev_t, table: &[mounts::Mount]) -> Self {
        let mut scope = Self {
            root_dev,
            group_mounts: HashSet::new(),
            skipped: Vec::new(),
        };
        for m in table {
            if !scope.contains(m.dev) {
                let reason = m.classify().err().map_or("other volume", |r| r.as_str());
                scope.skipped.push((m.on.clone(), reason));
            } else if m.on != root {
                scope.group_mounts.insert(m.on.clone());
            }
        }
        scope
    }

    fn contains(&self, dev: libc::dev_t) -> bool {
        dev == self.root_dev
    }
}

fn fstat_dev(fd: libc::c_int) -> io::Result<libc::dev_t> {
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st.st_dev)
    }
}

struct Pending {
    name: Vec<u8>,
    kind: Kind,
    state: State,
    detail: i32,
    flags: u32,
    ext_flags: u8,
    mtime: i64,
    size: Sizes,
    hardlink_alias: bool,
    descend: bool,
    /// `ATTR_CMNEXT_CLONEID`, or 0 when this entry is not a clone member.
    cloneid: u64,
    /// Low 32 bits of the file id, kept on the node for `refresh`.
    ino: u32,
    /// `link_key` of a multiply-linked file counted here, else 0.
    link_key: u128,
}

impl Shared {
    /// Expand one directory: read its entries, decide what to descend into,
    /// and splice the children into the arena as one contiguous block.
    fn expand(&self, task: &Task) {
        let fd = match open_dir(&task.path) {
            Ok(fd) => fd,
            Err(e) => {
                self.mark_failed(task.id, e.raw_os_error().unwrap_or(0));
                return;
            }
        };

        // Device identity, not path strings, decides whether we may enter.
        match fstat_dev(fd.as_raw_fd()) {
            Ok(dev) if self.volume.contains(dev) => {}
            Ok(_) => {
                self.mark_skipped(task.id, 0);
                return;
            }
            Err(e) => {
                self.mark_failed(task.id, e.raw_os_error().unwrap_or(0));
                return;
            }
        }

        let mut children: Vec<Pending> = Vec::new();
        let mut local = Stats::default();
        // Count directories we actually read, so the root is included and the
        // figure matches "directories opened".
        local.dirs += 1;
        let mut local_bytes: u64 = 0;
        let mut bulk = BulkDir::new(fd.as_raw_fd(), self.opts.buf_size);

        loop {
            match bulk.next_entry() {
                Ok(Some(e)) => {
                    if e.name.is_empty() || e.name == b"." || e.name == b".." {
                        continue;
                    }
                    if e.error != 0 {
                        local.errors += 1;
                        children.push(Pending {
                            name: e.name.clone(),
                            kind: Kind::Other,
                            state: err_state(e.error as i32),
                            detail: e.error as i32,
                            flags: 0,
                            ext_flags: 0,
                            mtime: 0,
                            size: Sizes::default(),
                            hardlink_alias: false,
                            descend: false,
                            cloneid: 0,
                            ino: 0,
                            link_key: 0,
                        });
                        continue;
                    }
                    let mut p = self.classify(&e, &task.path, &mut local);
                    if task.id == ROOT
                        && p.kind == Kind::Dir
                        && self.keep.get(&p.name) == Some(&p.ino)
                    {
                        p.descend = false;
                        p.state = State::Ok;
                    }
                    local_bytes += p.size.physical;
                    children.push(p);
                }
                Ok(None) => break,
                Err(e) => {
                    local.errors += 1;
                    let _ = e;
                    break;
                }
            }
        }
        drop(fd);

        // One lock acquisition per directory; children land contiguously.
        let mut subdirs: Vec<Task> = Vec::new();
        let mut clones: Vec<(NodeId, u64)> = Vec::new();
        let mut links: Vec<(u128, NodeId)> = Vec::new();
        {
            let mut tree = self.tree.lock().unwrap();
            let first = tree.len() as NodeId;
            let count = children.len() as u32;
            for c in &children {
                let id = tree.push(&c.name, task.id, c.kind, c.state);
                let n = &mut tree.nodes[id as usize];
                n.detail = c.detail;
                n.flags = c.flags;
                n.ext_flags = c.ext_flags;
                n.mtime = c.mtime;
                n.size = c.size;
                n.hardlink_alias = c.hardlink_alias;
                n.ino = c.ino;
                if c.cloneid != 0 {
                    clones.push((id, c.cloneid));
                }
                if c.link_key != 0 {
                    links.push((c.link_key, id));
                }
                if c.descend {
                    subdirs.push(Task {
                        id,
                        path: join(&task.path, &c.name),
                    });
                }
            }
            let p = &mut tree.nodes[task.id as usize];
            p.first_child = if count == 0 { NO_NODE } else { first };
            p.child_count = count;
        }
        // Merged after the tree lock is released: clone members are a small
        // minority, so this lock is almost never contended.
        if !clones.is_empty() {
            self.clone_of.lock().unwrap().extend(clones);
        }
        if !links.is_empty() {
            self.linked.lock().unwrap().extend(links);
        }

        self.p_dirs.fetch_add(local.dirs, Ordering::Relaxed);
        self.p_files.fetch_add(local.files, Ordering::Relaxed);
        self.p_bytes.fetch_add(local_bytes, Ordering::Relaxed);
        {
            let mut s = self.stats.lock().unwrap();
            s.dirs += local.dirs;
            s.files += local.files;
            s.symlinks += local.symlinks;
            s.hardlink_aliases += local.hardlink_aliases;
            s.dataless += local.dataless;
            s.compressed += local.compressed;
            s.sparse += local.sparse;
            s.clone_members += local.clone_members;
            s.denied_tcc += local.denied_tcc;
            s.denied_perm += local.denied_perm;
            s.errors += local.errors;
        }

        if !subdirs.is_empty() {
            let mut q = self.q.lock().unwrap();
            q.stack.extend(subdirs);
            self.cv.notify_all();
        }
    }

    fn classify(&self, e: &Entry, parent: &Path, local: &mut Stats) -> Pending {
        let ext = (e.ext_flags & 0xff) as u8;
        if e.is_dir() {
            let child_path = join(parent, &e.name);
            // A mount point inside our own volume group is reachable through
            // a firmlink elsewhere; entering it would double-count the volume.
            let is_group_mount = self.volume.group_mounts.contains(&child_path);
            // Dedupe on (volume, inode). Deduping directories is what makes
            // firmlink double-counting impossible: if we never descend a
            // subtree twice, its files cannot be visited twice either.
            let fresh = self.dedupe.claim(e.realfsid, e.fileid);
            let descend = fresh && !is_group_mount;
            return Pending {
                name: e.name.clone(),
                kind: Kind::Dir,
                state: if descend { State::Ok } else { State::Skipped },
                detail: 0,
                flags: e.flags,
                ext_flags: ext,
                mtime: e.mtime,
                size: Sizes::default(),
                hardlink_alias: false,
                descend,
                cloneid: 0,
                ino: e.fileid as u32,
                link_key: 0,
            };
        }

        if e.is_symlink() {
            local.symlinks += 1;
            return Pending {
                name: e.name.clone(),
                kind: Kind::Symlink,
                state: State::Ok,
                detail: 0,
                flags: e.flags,
                ext_flags: ext,
                mtime: e.mtime,
                size: Sizes::default(),
                hardlink_alias: false,
                descend: false,
                cloneid: 0,
                ino: e.fileid as u32,
                link_key: 0,
            };
        }

        if !e.is_file() {
            return Pending {
                name: e.name.clone(),
                kind: Kind::Other,
                state: State::Ok,
                detail: 0,
                flags: e.flags,
                ext_flags: ext,
                mtime: e.mtime,
                size: Sizes::default(),
                hardlink_alias: false,
                descend: false,
                cloneid: 0,
                ino: e.fileid as u32,
                link_key: 0,
            };
        }

        local.files += 1;
        if e.is_dataless() {
            local.dataless += 1;
        }
        if e.is_compressed() {
            local.compressed += 1;
        }
        if e.is_sparse() {
            local.sparse += 1;
        }

        // Only files with more than one link can be reached twice.
        let alias = if e.linkcount > 1 {
            !self.dedupe.claim(e.realfsid, e.fileid)
        } else {
            false
        };
        if alias {
            local.hardlink_aliases += 1;
        }

        let size = if alias { Sizes::default() } else { sizes_of(e) };

        let is_clone = !alias && e.shares_with_clones();
        if is_clone {
            local.clone_members += 1;
            self.families
                .record(e.cloneid, e.clone_refcnt, size.shared_clones);
        }

        Pending {
            name: e.name.clone(),
            kind: Kind::File,
            state: State::Ok,
            detail: 0,
            flags: e.flags,
            ext_flags: ext,
            mtime: e.mtime,
            size,
            hardlink_alias: alias,
            descend: false,
            cloneid: if is_clone { e.cloneid } else { 0 },
            ino: e.fileid as u32,
            // Only the counted link is recorded; aliases resolve to it.
            link_key: if e.linkcount > 1 && !alias { link_key(e.realfsid, e.fileid) } else { 0 },
        }
    }

    fn mark_failed(&self, id: NodeId, errno: i32) {
        let st = err_state(errno);
        {
            let mut tree = self.tree.lock().unwrap();
            let n = &mut tree.nodes[id as usize];
            n.set_state(st);
            n.detail = errno;
        }
        let mut s = self.stats.lock().unwrap();
        match st {
            State::DeniedTcc => s.denied_tcc += 1,
            State::DeniedPerm => s.denied_perm += 1,
            _ => s.errors += 1,
        }
    }

    fn mark_skipped(&self, id: NodeId, reason: i32) {
        let mut tree = self.tree.lock().unwrap();
        let n = &mut tree.nodes[id as usize];
        n.set_state(State::Skipped);
        n.detail = reason;
    }
}

/// Walk `root`, returning the full tree.
///
/// `progress` is called from a monitor thread roughly ten times a second.
pub fn scan(
    root: &Path,
    opts: Options,
    cancel: Arc<AtomicBool>,
    progress: Option<Box<dyn Fn(Progress) + Send>>,
) -> io::Result<ScanResult> {
    walk(root, opts, cancel, progress, HashMap::new(), 1 << 20)
}

/// `scan`, except that root folders matching `keep` (name -> `Node::ino`)
/// are listed but not entered. Their nodes come back as childless
/// placeholders for the caller to fill from a tree it already has.
pub(crate) fn walk(
    root: &Path,
    opts: Options,
    cancel: Arc<AtomicBool>,
    progress: Option<Box<dyn Fn(Progress) + Send>>,
    keep: HashMap<Vec<u8>, u32>,
    capacity: usize,
) -> io::Result<ScanResult> {
    let started = Instant::now();

    // Must happen before any worker thread exists: TRIGGER_RESOLVE is
    // process-scope only and returns EINVAL at thread scope.
    let policies = iopolicy::harden_process();

    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let table = mounts::mounts()?;
    let root_dev = {
        let c = std::ffi::CString::new(root.as_os_str().as_bytes())?;
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::stat(c.as_ptr(), &mut st) != 0 {
                return Err(io::Error::last_os_error());
            }
            st.st_dev
        }
    };

    let volume = VolumeScope::new(&root, root_dev, &table);

    let (volume_used, volume_total) = mounts::volume_used(&root).unwrap_or((0, 0));
    let root_is_volume_root = table.iter().any(|m| m.on == root);

    let mut tree = Tree::with_capacity(capacity);
    tree.push(root.as_os_str().as_bytes(), NO_NODE, Kind::Dir, State::Ok);

    let sh = Arc::new(Shared {
        q: Mutex::new(Queue {
            stack: vec![Task {
                id: ROOT,
                path: root.clone(),
            }],
            active: 0,
            quit: false,
        }),
        cv: Condvar::new(),
        tree: Mutex::new(tree),
        dedupe: Dedupe::new(),
        families: Families::new(),
        clone_of: Mutex::new(HashMap::new()),
        stats: Mutex::new(Stats::default()),
        volume,
        keep,
        linked: Mutex::new(HashMap::new()),
        opts: opts.clone(),
        cancel: cancel.clone(),
        p_dirs: AtomicU64::new(0),
        p_files: AtomicU64::new(0),
        p_bytes: AtomicU64::new(0),
    });

    let mut handles = Vec::new();
    for _ in 0..opts.threads.max(1) {
        let sh = Arc::clone(&sh);
        handles.push(std::thread::spawn(move || worker(sh)));
    }

    // Progress monitor.
    let monitor = progress.map(|cb| {
        let sh = Arc::clone(&sh);
        std::thread::spawn(move || loop {
            {
                let q = sh.q.lock().unwrap();
                if q.quit {
                    break;
                }
            }
            cb(Progress {
                dirs: sh.p_dirs.load(Ordering::Relaxed),
                files: sh.p_files.load(Ordering::Relaxed),
                physical: sh.p_bytes.load(Ordering::Relaxed),
            });
            std::thread::sleep(Duration::from_millis(100));
        })
    });

    for h in handles {
        let _ = h.join();
    }
    {
        let mut q = sh.q.lock().unwrap();
        q.quit = true;
        sh.cv.notify_all();
    }
    if let Some(m) = monitor {
        let _ = m.join();
    }

    let sh = Arc::try_unwrap(sh).ok().expect("workers still running");
    let mut tree = sh.tree.into_inner().unwrap();
    tree.rollup();
    tree.shrink();

    let mut stats = sh.stats.into_inner().unwrap();
    let skipped = sh.volume.skipped;
    stats.skipped_mounts = skipped.len() as u64;
    stats.elapsed = started.elapsed();

    Ok(ScanResult {
        tree,
        stats,
        root_path: root,
        skipped,
        families: sh.families.drain(),
        clone_of: sh.clone_of.into_inner().unwrap(),
        linked: sh.linked.into_inner().unwrap(),
        policies,
        volume_used,
        volume_total,
        root_is_volume_root,
        cancelled: cancel.load(Ordering::Relaxed),
        refreshes: 0,
        garbage: 0,
        followups: Vec::new(),
    })
}

fn worker(sh: Arc<Shared>) {
    loop {
        let task = {
            let mut q = sh.q.lock().unwrap();
            loop {
                if sh.cancel.load(Ordering::Relaxed) {
                    q.quit = true;
                    sh.cv.notify_all();
                    return;
                }
                if let Some(t) = q.stack.pop() {
                    q.active += 1;
                    break t;
                }
                if q.active == 0 {
                    // No work queued and nobody producing: we are done.
                    q.quit = true;
                    sh.cv.notify_all();
                    return;
                }
                q = sh.cv.wait(q).unwrap();
            }
        };

        sh.expand(&task);

        let mut q = sh.q.lock().unwrap();
        q.active -= 1;
        // Wake everyone: either there is new work, or we just went idle and
        // the others need to observe that the scan is finished.
        sh.cv.notify_all();
    }
}

/// Add what node `n` contributed to `Stats` when it was walked, mirroring
/// `expand`/`classify`. `refresh` uses it to take dropped nodes back out.
pub(crate) fn tally(n: &crate::model::Node, clone_member: bool, s: &mut Stats) {
    use crate::sys::ffi::{EF_IS_SPARSE, SF_DATALESS, UF_COMPRESSED};
    match n.kind() {
        Kind::Dir if n.state() == State::Ok => s.dirs += 1,
        Kind::Symlink => s.symlinks += 1,
        Kind::File => {
            s.files += 1;
            s.dataless += (n.flags & SF_DATALESS != 0) as u64;
            s.compressed += (n.flags & UF_COMPRESSED != 0) as u64;
            s.sparse += (n.ext_flags as u64 & EF_IS_SPARSE != 0) as u64;
            s.hardlink_aliases += n.hardlink_alias as u64;
            s.clone_members += clone_member as u64;
        }
        _ => {}
    }
    match (n.kind(), n.state()) {
        (_, State::Ok | State::Skipped) => {}
        // An entry the listing itself reported an error for: `expand` counts
        // every one as an error, whatever state its errno maps to.
        (Kind::Other, _) => s.errors += 1,
        (_, State::DeniedTcc) => s.denied_tcc += 1,
        (_, State::DeniedPerm) => s.denied_perm += 1,
        (_, State::Error) => s.errors += 1,
    }
}

impl Stats {
    pub(crate) fn add(&mut self, o: &Stats) {
        self.merge(o, |a, b| a + b);
    }
    pub(crate) fn sub(&mut self, o: &Stats) {
        self.merge(o, u64::saturating_sub);
    }
    fn merge(&mut self, o: &Stats, f: impl Fn(u64, u64) -> u64) {
        self.dirs = f(self.dirs, o.dirs);
        self.files = f(self.files, o.files);
        self.symlinks = f(self.symlinks, o.symlinks);
        self.hardlink_aliases = f(self.hardlink_aliases, o.hardlink_aliases);
        self.dataless = f(self.dataless, o.dataless);
        self.compressed = f(self.compressed, o.compressed);
        self.sparse = f(self.sparse, o.sparse);
        self.clone_members = f(self.clone_members, o.clone_members);
        self.denied_tcc = f(self.denied_tcc, o.denied_tcc);
        self.denied_perm = f(self.denied_perm, o.denied_perm);
        self.errors = f(self.errors, o.errors);
    }
}

/// Number of distinct (volume, inode) pairs recorded — for diagnostics.
impl ScanResult {
    pub fn dedupe_note(&self) -> String {
        format!("{} hardlink aliases folded", self.stats.hardlink_aliases)
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;
    use crate::sys::ffi::{MNT_LOCAL, MNT_REMOVABLE};

    fn apfs(path: &str, dev: libc::dev_t) -> mounts::Mount {
        mounts::Mount {
            on: path.into(),
            from: String::new(),
            fstype: "apfs".into(),
            flags: MNT_LOCAL,
            dev,
            total_bytes: 0,
            free_bytes: 0,
        }
    }

    #[test]
    fn startup_keeps_firmlinks_but_skips_data_mount_and_other_local_disks() {
        let data = "/System/Volumes/Data";
        let other = apfs("/Volumes/Second", 2);
        assert!(other.classify().is_ok());
        let table = [apfs("/", 1), apfs(data, 1), other];
        let scope = VolumeScope::new(Path::new("/"), 1, &table);
        assert!(scope.contains(1));
        assert!(!scope.contains(2));
        assert_eq!(scope.group_mounts, HashSet::from([PathBuf::from(data)]));
        assert_eq!(scope.skipped, vec![(table[2].on.clone(), "other volume")]);
    }

    #[test]
    fn explicitly_selected_external_is_entered_and_not_reported_as_skipped() {
        let mut external = apfs("/Volumes/External", 2);
        external.flags |= MNT_REMOVABLE;
        assert!(external.classify().is_err());
        let table = [apfs("/", 1), external];
        let scope = VolumeScope::new(&table[1].on, 2, &table);
        assert!(scope.contains(2));
        assert!(!scope.contains(1));
        assert!(scope.group_mounts.is_empty());
        assert_eq!(scope.skipped, vec![(table[0].on.clone(), "other volume")]);
    }

    #[test]
    fn device_lookup_preserves_errno() {
        assert_eq!(fstat_dev(-1).unwrap_err().raw_os_error(), Some(libc::EBADF));
    }
}
