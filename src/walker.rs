use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use crossbeam_deque::{Injector, Stealer, Worker};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::sync::Mutex;

use crate::cli::{Cli, HashAlgorithm};
use crate::dirent::{DirBuffer, DirectoryReader};
use crate::exec::CommandExecutor;
use crate::io_util::read_retry;
use crate::matcher::{ContentMatcher, Matcher, RawType};
use crate::printer::Summary;
use crate::statx::{FileMeta, query_statx, query_statx_at};
use ftool_common::{SizeFilter, TimeFilter};

const READ_BUF_SIZE: usize = 65536;

#[derive(Clone, Debug)]
pub struct MatchRecord {
    pub path: PathBuf,
    pub raw_type: RawType,
    pub size: u64,
    pub lines: Option<u64>,
    pub crc32: Option<u32>,
    pub sha256: Option<[u8; 32]>,
    pub mtime_sec: i64,
    pub mode: u32,
    pub is_exec: bool,
    pub uid: Option<u32>,
    pub score: i32,
}

pub struct WalkContext {
    pub matcher: Arc<Matcher>,
    pub content_matcher: Option<Arc<ContentMatcher>>,
    pub size_filter: Option<SizeFilter>,
    pub time_filter: Option<TimeFilter>,
    pub owners: Option<Arc<Vec<u32>>>,
    pub exclude: Arc<Vec<Vec<u8>>>,
    pub executor: Option<Arc<CommandExecutor>>,
    pub exec_failures: Arc<Mutex<Option<anyhow::Error>>>,
    pub exec_summary: Option<Arc<Mutex<Summary>>>,
    pub needs_lines: bool,
    pub hash_max_size: Option<u64>,
    pub stop_flag: Arc<AtomicBool>,
    pub match_counter: Arc<AtomicUsize>,
    pub needs_stat: bool,
    pub empty: bool,
    pub min_depth: Option<usize>,
    pub follow: bool,
}

/// One node of a directory ancestry chain used for cycle detection when
/// following symlinks. Sharing nodes with `Arc` makes extending the chain
/// O(1) instead of cloning the whole ancestor set for every directory.
struct AncestorNode {
    dev: u64,
    ino: u64,
    canonical: Option<Box<Path>>,
    parent: Option<Arc<AncestorNode>>,
}

impl AncestorNode {
    fn contains(&self, dev: u64, ino: u64, canonical: Option<&Path>) -> bool {
        let mut current = Some(self);
        if ino == 0 {
            let Some(canonical) = canonical else {
                return false;
            };
            while let Some(node) = current {
                if node.canonical.as_deref() == Some(canonical) {
                    return true;
                }
                current = node.parent.as_deref();
            }
        } else {
            while let Some(node) = current {
                if node.ino != 0 && node.dev == dev && node.ino == ino {
                    return true;
                }
                current = node.parent.as_deref();
            }
        }
        false
    }
}

fn ancestor_canonical(path: &Path, meta: &std::fs::Metadata) -> Option<Box<Path>> {
    if meta.ino() == 0 {
        std::fs::canonicalize(path)
            .ok()
            .map(PathBuf::into_boxed_path)
    } else {
        None
    }
}

struct DirTask {
    path: PathBuf,
    depth: usize,
    gitignores: Arc<Vec<Gitignore>>,
    ancestors: Option<Arc<AncestorNode>>,
    root_dev: Option<u64>,
    root_is_fs_root: bool,
}

/// Registers a match and returns whether it may be emitted.
///
/// The limit is only enforced when matches are executed inline (`-X`); in
/// streaming mode the printer enforces it exactly, and in collector mode
/// results are truncated after collection.
fn acquire_match_slot(counter: &AtomicUsize, stop_flag: &AtomicBool, limit: Option<usize>) -> bool {
    match limit {
        Some(max) => {
            let prev = counter.fetch_add(1, Ordering::Relaxed);
            if prev < max {
                true
            } else {
                counter.fetch_sub(1, Ordering::Relaxed);
                stop_flag.store(true, Ordering::Relaxed);
                false
            }
        }
        None => {
            counter.fetch_add(1, Ordering::Relaxed);
            true
        }
    }
}

#[derive(Clone)]
struct EntryFilters {
    min_depth: Option<usize>,
    content_matcher: Option<Arc<ContentMatcher>>,
    size_filter: Option<SizeFilter>,
    time_filter: Option<TimeFilter>,
    owners: Option<Arc<Vec<u32>>>,
    needs_stat: bool,
    needs_lines: bool,
    hash_algo: HashAlgorithm,
    hash_max_size: Option<u64>,
    empty: bool,
    follow: bool,
}

enum StatSource<'a> {
    Path(&'a Path),
    At { dir_fd: libc::c_int, name: &'a [u8] },
}

impl StatSource<'_> {
    fn query(&self, follow_symlinks: bool) -> Result<FileMeta> {
        match self {
            Self::Path(path) => query_statx(path, follow_symlinks),
            Self::At { dir_fd, name } => query_statx_at(*dir_fd, name, follow_symlinks),
        }
    }
}

struct EntryStats {
    score: i32,
    size: u64,
    lines: Option<u64>,
    crc32: Option<u32>,
    sha256: Option<[u8; 32]>,
    mtime_sec: i64,
    mode: u32,
    is_exec: bool,
    uid: Option<u32>,
}

struct EntryEvaluator {
    filters: EntryFilters,
    read_buf: Vec<u8>,
    lower_buf: Vec<u8>,
}

impl EntryEvaluator {
    fn new(filters: EntryFilters) -> Self {
        Self {
            filters,
            read_buf: vec![0u8; READ_BUF_SIZE],
            lower_buf: Vec::new(),
        }
    }

    fn hash_file_crc32(&mut self, path: &Path) -> Option<u32> {
        let Ok(mut file) = std::fs::File::open(path) else {
            return None;
        };

        let mut hasher = crc32fast::Hasher::new();
        loop {
            let n = match read_retry(&mut file, &mut self.read_buf) {
                Ok(n) => n,
                Err(_) => return None,
            };
            if n == 0 {
                return Some(hasher.finalize());
            }
            hasher.update(&self.read_buf[..n]);
        }
    }

    fn hash_file_sha256(&mut self, path: &Path) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};

        let Ok(mut file) = std::fs::File::open(path) else {
            return None;
        };

        let mut hasher = Sha256::new();
        loop {
            let n = match read_retry(&mut file, &mut self.read_buf) {
                Ok(n) => n,
                Err(_) => return None,
            };
            if n == 0 {
                return Some(hasher.finalize().into());
            }
            hasher.update(&self.read_buf[..n]);
        }
    }

    fn count_lines(&mut self, path: &Path) -> Option<u64> {
        let mut file = std::fs::File::open(path).ok()?;

        let mut lines = 0u64;
        let mut first_chunk = true;
        loop {
            let n = match read_retry(&mut file, &mut self.read_buf) {
                Ok(n) => n,
                Err(_) => return None,
            };
            if n == 0 {
                return Some(lines);
            }
            let chunk = &self.read_buf[..n];
            if first_chunk {
                first_chunk = false;
                if memchr::memchr(0, chunk).is_some() {
                    return Some(0);
                }
            }
            lines += memchr::memchr_iter(b'\n', chunk).count() as u64;
        }
    }

    fn evaluate(
        &mut self,
        match_score: Option<i32>,
        raw_type: RawType,
        path: &Path,
        stat_source: StatSource<'_>,
        depth: usize,
        initial_mode: u32,
    ) -> Option<EntryStats> {
        let score = match_score?;

        let mut matches_all = true;

        if let Some(min) = self.filters.min_depth
            && depth < min
        {
            matches_all = false;
        }

        if let Some(cm) = &self.filters.content_matcher {
            if raw_type == RawType::File {
                if !cm.matches_file(path, &mut self.read_buf, &mut self.lower_buf) {
                    matches_all = false;
                }
            } else {
                matches_all = false;
            }
        }

        let mut size = 0u64;
        let mut mtime_sec = 0i64;
        let mut mode = initial_mode;
        let mut is_exec = (mode & 0o111) != 0;
        let mut uid = None;

        if self.filters.needs_stat
            || self.filters.size_filter.is_some()
            || self.filters.time_filter.is_some()
            || self.filters.owners.is_some()
        {
            let follow_metadata = self.filters.follow && raw_type != RawType::Symlink;
            match stat_source.query(follow_metadata) {
                Ok(file_meta) => {
                    size = file_meta.size;
                    mtime_sec = file_meta.mtime_sec;
                    mode = file_meta.mode;
                    is_exec = file_meta.is_executable;
                    uid = Some(file_meta.uid);

                    if let Some(sf) = self.filters.size_filter
                        && (raw_type != RawType::File || !sf.matches(size))
                    {
                        matches_all = false;
                    }
                    if let Some(tf) = self.filters.time_filter
                        && !tf.matches(mtime_sec)
                    {
                        matches_all = false;
                    }
                    if let Some(owners) = &self.filters.owners
                        && !owners.contains(&file_meta.uid)
                    {
                        matches_all = false;
                    }
                }
                Err(_) => {
                    if self.filters.size_filter.is_some()
                        || self.filters.time_filter.is_some()
                        || self.filters.owners.is_some()
                        || self.filters.empty
                    {
                        matches_all = false;
                    }
                }
            }
        }

        if self.filters.empty {
            match raw_type {
                RawType::File => {
                    if size != 0 {
                        matches_all = false;
                    }
                }
                RawType::Directory => {
                    if !is_dir_empty(path) {
                        matches_all = false;
                    }
                }
                _ => {
                    matches_all = false;
                }
            }
        }

        let lines = None;
        let crc32 = None;
        let sha256 = None;

        if matches_all {
            Some(EntryStats {
                score,
                size,
                lines,
                crc32,
                sha256,
                mtime_sec,
                mode,
                is_exec,
                uid,
            })
        } else {
            None
        }
    }

    /// Runs the expensive per-file work (content reads for `--lines` and
    /// `--hash`). Must only be called after a limit slot was reserved, so
    /// `--limit` never pays for files that will not be emitted.
    fn fill_heavy(&mut self, stats: &mut EntryStats, raw_type: RawType, path: &Path) {
        if raw_type != RawType::File {
            return;
        }

        if self.filters.needs_lines {
            stats.lines = self.count_lines(path);
        }

        if let Some(max_size) = self.filters.hash_max_size
            && stats.size <= max_size
        {
            match self.filters.hash_algo {
                HashAlgorithm::Crc32 => stats.crc32 = self.hash_file_crc32(path),
                HashAlgorithm::Sha256 => stats.sha256 = self.hash_file_sha256(path),
            }
        }
    }
}

struct MatchSink<'a> {
    counter: &'a AtomicUsize,
    stop_flag: &'a AtomicBool,
    limit: Option<usize>,
    executor: Option<&'a CommandExecutor>,
    failures: &'a Mutex<Option<anyhow::Error>>,
    summary: Option<&'a Mutex<Summary>>,
    sender: &'a Sender<MatchRecord>,
}

impl MatchSink<'_> {
    /// Reserves an emit slot before any expensive work runs.
    fn acquire(&self) -> bool {
        acquire_match_slot(self.counter, self.stop_flag, self.limit)
    }

    fn emit(&self, path: &Path, raw_type: RawType, stats: EntryStats) {
        let record = MatchRecord {
            path: path.to_path_buf(),
            raw_type,
            size: stats.size,
            lines: stats.lines,
            crc32: stats.crc32,
            sha256: stats.sha256,
            mtime_sec: stats.mtime_sec,
            mode: stats.mode,
            is_exec: stats.is_exec,
            uid: stats.uid,
            score: stats.score,
        };

        if let Some(exec) = self.executor {
            match exec.execute(path) {
                Ok(()) => {
                    if let Some(summary) = self.summary {
                        summary
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .update(&record);
                    }
                }
                Err(err) => {
                    let mut slot = self
                        .failures
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if slot.is_none() {
                        *slot = Some(err.context(format!(
                            "while executing a command for '{}'",
                            path.display()
                        )));
                    }
                }
            }
            return;
        }

        if self.sender.send(record).is_err() {
            self.stop_flag.store(true, Ordering::Relaxed);
        }
    }
}

fn find_task<T>(local: &Worker<T>, injector: &Injector<T>, stealers: &[Stealer<T>]) -> Option<T> {
    if let Some(task) = local.pop() {
        return Some(task);
    }

    loop {
        match injector.steal_batch_and_pop(local) {
            crossbeam_deque::Steal::Success(task) => return Some(task),
            crossbeam_deque::Steal::Retry => continue,
            crossbeam_deque::Steal::Empty => break,
        }
    }

    for stealer in stealers {
        loop {
            match stealer.steal_batch_and_pop(local) {
                crossbeam_deque::Steal::Success(task) => return Some(task),
                crossbeam_deque::Steal::Retry => continue,
                crossbeam_deque::Steal::Empty => break,
            }
        }
    }

    None
}

fn is_smart_ignored(name: &[u8]) -> bool {
    matches!(
        name,
        b".git"
            | b".hg"
            | b".svn"
            | b"node_modules"
            | b"target"
            | b".cache"
            | b"__pycache__"
            | b".gradle"
            | b".cargo"
            | b"lost+found"
    ) || name.eq_ignore_ascii_case(b"$RECYCLE.BIN")
        || name.eq_ignore_ascii_case(b"System Volume Information")
        || name.eq_ignore_ascii_case(b"$Extend")
}

fn is_virtual_fs(name: &[u8]) -> bool {
    matches!(name, b"proc" | b"sys" | b"dev" | b"run")
}

fn dir_has_gitignore(path: &Path, entries: &DirBuffer) -> bool {
    entries.entries().any(|entry| {
        entry.name == b".gitignore"
            && match entry.raw_type {
                RawType::File => true,
                RawType::Symlink => std::fs::metadata(path.join(".gitignore"))
                    .map(|meta| meta.is_file())
                    .unwrap_or(false),
                _ => false,
            }
    })
}

fn is_dir_empty(path: &Path) -> bool {
    let Ok(mut read_dir) = std::fs::read_dir(path) else {
        return false;
    };
    read_dir.next().is_none()
}

fn parse_root_list(data: &[u8]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if data.contains(&0) {
        for entry in data.split(|byte| *byte == 0) {
            if !entry.is_empty() {
                roots.push(PathBuf::from(OsString::from_vec(entry.to_vec())));
            }
        }
    } else {
        for line in data.split(|byte| *byte == b'\n') {
            let entry = line.strip_suffix(b"\r").unwrap_or(line);
            if !entry.is_empty() {
                roots.push(PathBuf::from(OsString::from_vec(entry.to_vec())));
            }
        }
    }
    roots
}

fn read_root_list(source: &Path) -> Result<Vec<PathBuf>> {
    let data = if source == Path::new("-") {
        let mut buffer = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut buffer)
            .context("failed to read search roots from stdin")?;
        buffer
    } else {
        std::fs::read(source)
            .with_context(|| format!("cannot read files-from '{}'", source.display()))?
    };
    Ok(parse_root_list(&data))
}

fn resolve_roots(cli: &Cli) -> Result<Vec<PathBuf>> {
    let mut roots = match &cli.files_from {
        Some(source) => read_root_list(source)?,
        None => vec![cli.path.clone().unwrap_or_else(|| PathBuf::from("."))],
    };
    if cli.files_from.is_some() && cli.absolute_path {
        for root in &mut roots {
            *root = std::path::absolute(&*root)
                .with_context(|| format!("cannot resolve path '{}'", root.display()))?;
        }
    }
    Ok(roots)
}

pub fn walk(cli: &Cli, ctx: WalkContext, sender: Sender<MatchRecord>) -> Result<()> {
    let thread_count = cli.threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    });

    let roots = resolve_roots(cli)?;

    let walker_limit = if cli.sort.is_some() || cli.exec_batch.is_some() || cli.tree {
        None
    } else {
        cli.limit
    };

    let filters = EntryFilters {
        min_depth: ctx.min_depth,
        content_matcher: ctx.content_matcher.clone(),
        size_filter: ctx.size_filter,
        time_filter: ctx.time_filter,
        owners: ctx.owners.clone(),
        needs_stat: ctx.needs_stat,
        needs_lines: ctx.needs_lines,
        hash_algo: cli.hash_algo.unwrap_or(HashAlgorithm::Crc32),
        hash_max_size: ctx.hash_max_size,
        empty: ctx.empty,
        follow: ctx.follow,
    };

    let mut root_evaluator = EntryEvaluator::new(filters.clone());
    let exec_failures = Arc::clone(&ctx.exec_failures);
    let walk_failures = Arc::new(Mutex::new(None));
    let exec_summary = ctx.exec_summary.clone();
    let root_sink = MatchSink {
        counter: &ctx.match_counter,
        stop_flag: &ctx.stop_flag,
        limit: walker_limit,
        executor: ctx.executor.as_deref(),
        failures: &exec_failures,
        summary: exec_summary.as_deref(),
        sender: &sender,
    };

    let mut root_entries = Vec::with_capacity(roots.len());
    for root_path in roots {
        let meta = if ctx.follow {
            std::fs::metadata(&root_path)
        } else {
            std::fs::symlink_metadata(&root_path)
        }
        .with_context(|| format!("cannot access search root '{}'", root_path.display()))?;
        let raw_type = if meta.is_dir() {
            RawType::Directory
        } else if meta.is_file() {
            RawType::File
        } else if meta.is_symlink() {
            RawType::Symlink
        } else {
            RawType::Other
        };
        let root_is_fs_root = meta.is_dir()
            && std::fs::metadata("/")
                .map(|fs_root| fs_root.dev() == meta.dev() && fs_root.ino() == meta.ino())
                .unwrap_or(false);
        root_entries.push((root_path, meta, raw_type, root_is_fs_root));
    }

    let injector = Arc::new(Injector::<DirTask>::new());
    for (root_path, meta, raw_type, root_is_fs_root) in root_entries {
        // `.`, `..` and `/` have no file name, but they are still valid start
        // points and must behave like `find` with `-maxdepth 0`.
        let root_name = root_path
            .file_name()
            .unwrap_or_else(|| root_path.as_os_str());
        let match_score = ctx.matcher.matches_with_path(
            root_name.as_bytes(),
            root_path.as_os_str().as_bytes(),
            raw_type,
        );

        if let Some(mut stats) = root_evaluator.evaluate(
            match_score,
            raw_type,
            &root_path,
            StatSource::Path(&root_path),
            0,
            meta.permissions().mode(),
        ) && root_sink.acquire()
        {
            root_evaluator.fill_heavy(&mut stats, raw_type, &root_path);
            root_sink.emit(&root_path, raw_type, stats);
        }

        if !meta.is_dir() || cli.max_depth == Some(0) {
            continue;
        }

        let mut initial_stack = Vec::new();
        if !cli.no_ignore {
            let root_gi_file = root_path.join(".gitignore");
            if root_gi_file.is_file() {
                let mut builder = GitignoreBuilder::new(&root_path);
                let _ = builder.add(root_gi_file);
                if let Ok(gi) = builder.build() {
                    initial_stack.push(gi);
                }
            }
        }
        for ignore_file in &cli.ignore_file {
            let mut builder = GitignoreBuilder::new(&root_path);
            if let Some(err) = builder.add(ignore_file) {
                return Err(anyhow::anyhow!(
                    "cannot read ignore file '{}': {err}",
                    ignore_file.display()
                ));
            }
            let gi = builder.build().map_err(|err| {
                anyhow::anyhow!("invalid ignore file '{}': {err}", ignore_file.display())
            })?;
            initial_stack.push(gi);
        }

        let initial_ancestors = if ctx.follow {
            Some(Arc::new(AncestorNode {
                dev: meta.dev(),
                ino: meta.ino(),
                canonical: ancestor_canonical(&root_path, &meta),
                parent: None,
            }))
        } else {
            None
        };

        injector.push(DirTask {
            path: root_path,
            depth: 0,
            gitignores: Arc::new(initial_stack),
            ancestors: initial_ancestors,
            root_dev: if cli.one_file_system {
                Some(meta.dev())
            } else {
                None
            },
            root_is_fs_root,
        });
    }

    if injector.is_empty() {
        return Ok(());
    }

    let mut workers = Vec::with_capacity(thread_count);
    let mut stealers = Vec::with_capacity(thread_count);

    for _ in 0..thread_count {
        let worker = Worker::<DirTask>::new_fifo();
        stealers.push(worker.stealer());
        workers.push(worker);
    }

    let active_threads = Arc::new(AtomicUsize::new(0));
    let stealers = Arc::new(stealers);

    let mut handles = Vec::with_capacity(thread_count);
    let mut spawn_error = None;

    for (worker_index, worker) in workers.into_iter().enumerate() {
        let injector = Arc::clone(&injector);
        let stealers = Arc::clone(&stealers);
        let active_threads = Arc::clone(&active_threads);
        let stop_flag = Arc::clone(&ctx.stop_flag);
        let matcher = Arc::clone(&ctx.matcher);
        let executor = ctx.executor.as_ref().map(Arc::clone);
        let failures = Arc::clone(&exec_failures);
        let read_failures = Arc::clone(&walk_failures);
        let summary = exec_summary.clone();
        let exclude = Arc::clone(&ctx.exclude);
        let sender = sender.clone();
        let match_counter = Arc::clone(&ctx.match_counter);
        let follow = ctx.follow;
        let filters = filters.clone();
        let hidden = cli.hidden;
        let no_ignore = cli.no_ignore;
        let no_smart_ignore = cli.no_smart_ignore;
        let max_depth = cli.max_depth;

        let thread_stealers: Vec<Stealer<DirTask>> = stealers
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != worker_index)
            .map(|(_, s)| s.clone())
            .collect();

        let spawn_result = thread::Builder::new()
            .name(format!("ffind-worker-{worker_index}"))
            .spawn(move || {
                let mut reader = DirectoryReader::new();
                let mut dir_buffer = DirBuffer::new();
                let mut evaluator = EntryEvaluator::new(filters);
                let sink = MatchSink {
                    counter: &match_counter,
                    stop_flag: &stop_flag,
                    limit: walker_limit,
                    executor: executor.as_deref(),
                    failures: &failures,
                    summary: summary.as_deref(),
                    sender: &sender,
                };
                let mut was_active = false;
                let mut idle_spins = 0u32;

                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }

                    if let Some(task) = find_task(&worker, &injector, &thread_stealers) {
                        idle_spins = 0;
                        if !was_active {
                            active_threads.fetch_add(1, Ordering::SeqCst);
                            was_active = true;
                        }

                        let DirTask {
                            path: task_path,
                            depth: task_depth,
                            gitignores: mut task_gitignores,
                            ancestors: task_ancestors,
                            root_dev,
                            root_is_fs_root,
                        } = task;
                        let next_depth = task_depth + 1;
                        let skip_virtual_fs = task_depth == 0 && root_is_fs_root;

                        let read_result = reader.read_entries_into(&task_path, &mut dir_buffer);
                        if read_result.is_ok() {
                            if !no_ignore
                                && task_depth > 0
                                && dir_has_gitignore(&task_path, &dir_buffer)
                            {
                                let mut builder = GitignoreBuilder::new(&task_path);
                                let _ = builder.add(task_path.join(".gitignore"));
                                if let Ok(gi) = builder.build() {
                                    let mut new_stack = (*task_gitignores).clone();
                                    new_stack.push(gi);
                                    task_gitignores = Arc::new(new_stack);
                                }
                            }
                            let dir_fd = reader.dir_fd();
                            for entry in dir_buffer.entries() {
                                if stop_flag.load(Ordering::Relaxed) {
                                    break;
                                }

                                // Entries deeper than --max-depth are never matched
                                // (find -maxdepth semantics: the start point is depth 0).
                                if let Some(max) = max_depth
                                    && next_depth > max
                                {
                                    continue;
                                }

                                if !hidden && entry.name.first() == Some(&b'.') {
                                    continue;
                                }

                                let is_symlink = entry.raw_type == RawType::Symlink;
                                let is_native_dir = entry.raw_type == RawType::Directory;
                                let mut child_path: Option<PathBuf> = None;

                                let (effective_raw_type, is_directory) = if follow && is_symlink {
                                    let symlink_path =
                                        task_path.join(OsStr::from_bytes(entry.name));
                                    let resolved =
                                        if let Ok(target_meta) = std::fs::metadata(&symlink_path) {
                                            if target_meta.is_dir() {
                                                (RawType::Directory, true)
                                            } else if target_meta.is_file() {
                                                (RawType::File, false)
                                            } else {
                                                (RawType::Other, false)
                                            }
                                        } else {
                                            (RawType::Symlink, false)
                                        };
                                    child_path = Some(symlink_path);
                                    resolved
                                } else {
                                    (entry.raw_type, is_native_dir)
                                };

                                if !no_ignore
                                    && skip_virtual_fs
                                    && is_directory
                                    && is_virtual_fs(entry.name)
                                {
                                    continue;
                                }

                                if !no_ignore
                                    && !no_smart_ignore
                                    && is_directory
                                    && is_smart_ignored(entry.name)
                                {
                                    continue;
                                }

                                if !exclude.is_empty()
                                    && exclude.iter().any(|pattern| {
                                        memchr::memmem::find(entry.name, pattern).is_some()
                                    })
                                {
                                    continue;
                                }

                                let match_score = if matcher.uses_full_path() {
                                    if child_path.is_none() {
                                        child_path =
                                            Some(task_path.join(OsStr::from_bytes(entry.name)));
                                    }
                                    let path = child_path.as_deref().unwrap_or(task_path.as_path());
                                    matcher.matches_with_path(
                                        entry.name,
                                        path.as_os_str().as_bytes(),
                                        effective_raw_type,
                                    )
                                } else {
                                    matcher.matches_with_path(
                                        entry.name,
                                        entry.name,
                                        effective_raw_type,
                                    )
                                };
                                let entry_matched = match_score.is_some();

                                if !entry_matched && !is_directory {
                                    continue;
                                }

                                if child_path.is_none() {
                                    child_path =
                                        Some(task_path.join(OsStr::from_bytes(entry.name)));
                                }
                                let child_path =
                                    child_path.as_deref().unwrap_or(task_path.as_path());

                                let ignored = if !task_gitignores.is_empty() {
                                    let mut ignored = false;
                                    for gi in task_gitignores.iter().rev() {
                                        match gi
                                            .matched_path_or_any_parents(child_path, is_directory)
                                        {
                                            ignore::Match::Whitelist(_) => break,
                                            ignore::Match::Ignore(_) => {
                                                ignored = true;
                                                break;
                                            }
                                            ignore::Match::None => continue,
                                        }
                                    }
                                    ignored
                                } else {
                                    false
                                };
                                if ignored {
                                    continue;
                                }

                                if entry_matched
                                    && let Some(mut stats) = evaluator.evaluate(
                                        match_score,
                                        effective_raw_type,
                                        child_path,
                                        match dir_fd {
                                            Some(dir_fd) => StatSource::At {
                                                dir_fd,
                                                name: entry.name,
                                            },
                                            None => StatSource::Path(child_path),
                                        },
                                        next_depth,
                                        0,
                                    )
                                    && sink.acquire()
                                {
                                    evaluator.fill_heavy(
                                        &mut stats,
                                        effective_raw_type,
                                        child_path,
                                    );
                                    sink.emit(child_path, effective_raw_type, stats);
                                }

                                if is_directory {
                                    let can_recurse = match max_depth {
                                        Some(max) => next_depth < max,
                                        None => true,
                                    };

                                    if can_recurse {
                                        let mut should_descend = true;

                                        let child_ancestors = if let Some(ancestors) =
                                            &task_ancestors
                                        {
                                            if let Ok(dir_meta) = std::fs::metadata(child_path) {
                                                let dev = dir_meta.dev();
                                                let ino = dir_meta.ino();
                                                let canonical =
                                                    ancestor_canonical(child_path, &dir_meta);
                                                if ancestors.contains(
                                                    dev,
                                                    ino,
                                                    canonical.as_deref(),
                                                ) {
                                                    should_descend = false;
                                                    None
                                                } else {
                                                    Some(Arc::new(AncestorNode {
                                                        dev,
                                                        ino,
                                                        canonical,
                                                        parent: Some(Arc::clone(ancestors)),
                                                    }))
                                                }
                                            } else {
                                                should_descend = false;
                                                None
                                            }
                                        } else {
                                            None
                                        };

                                        if should_descend && let Some(expected_dev) = root_dev {
                                            let child_meta_res = if follow {
                                                std::fs::metadata(child_path)
                                            } else {
                                                std::fs::symlink_metadata(child_path)
                                            };
                                            let same_filesystem = child_meta_res
                                                .map(|child_meta| child_meta.dev() == expected_dev)
                                                .unwrap_or(false);
                                            if !same_filesystem {
                                                should_descend = false;
                                            }
                                        }

                                        if should_descend {
                                            let child_gitignores = Arc::clone(&task_gitignores);
                                            worker.push(DirTask {
                                                path: child_path.to_path_buf(),
                                                depth: next_depth,
                                                gitignores: child_gitignores,
                                                ancestors: child_ancestors,
                                                root_dev,
                                                root_is_fs_root,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        reader.release_dir();
                        if let Err(err) = read_result {
                            let mut failure = read_failures
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if failure.is_none() {
                                *failure = Some(err.context(format!(
                                    "while reading directory '{}'",
                                    task_path.display()
                                )));
                            }
                        }
                    } else {
                        if was_active {
                            active_threads.fetch_sub(1, Ordering::SeqCst);
                            was_active = false;
                        }

                        if active_threads.load(Ordering::SeqCst) == 0 && injector.is_empty() {
                            let all_empty = stealers.iter().all(|s| s.is_empty());
                            if all_empty {
                                break;
                            }
                        }

                        // Spin briefly for handoffs, then back off with short
                        // sleeps so idle workers do not burn a core while another
                        // thread is busy with a slow entry (`--hash`, `--lines`).
                        if idle_spins < 8 {
                            idle_spins += 1;
                            thread::yield_now();
                        } else {
                            thread::sleep(Duration::from_micros(100));
                        }
                    }
                }
            });

        match spawn_result {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                spawn_error = Some(err);
                break;
            }
        }
    }

    if let Some(err) = spawn_error {
        ctx.stop_flag.store(true, Ordering::Relaxed);
        for handle in handles {
            let _ = handle.join();
        }
        return Err(anyhow::anyhow!("failed to spawn worker thread: {err}"));
    }

    let mut panicked = false;
    for handle in handles {
        if handle.join().is_err() {
            panicked = true;
        }
    }
    if panicked {
        return Err(anyhow::anyhow!("a worker thread panicked"));
    }

    if let Some(err) = walk_failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        return Err(err);
    }

    if let Some(err) = exec_failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filters(empty: bool, needs_lines: bool) -> EntryFilters {
        EntryFilters {
            min_depth: None,
            content_matcher: None,
            size_filter: None,
            time_filter: None,
            owners: None,
            needs_stat: empty,
            needs_lines,
            hash_algo: HashAlgorithm::Crc32,
            hash_max_size: None,
            empty,
            follow: false,
        }
    }

    #[test]
    fn test_empty_does_not_match_when_stat_fails() {
        let mut evaluator = EntryEvaluator::new(filters(true, false));
        let missing = std::env::temp_dir().join("ffind_missing_empty_probe");
        assert!(
            evaluator
                .evaluate(
                    Some(0),
                    RawType::File,
                    &missing,
                    StatSource::Path(&missing),
                    1,
                    0,
                )
                .is_none()
        );
    }

    #[test]
    fn test_count_lines_returns_none_for_unreadable_path() {
        let mut evaluator = EntryEvaluator::new(filters(false, true));
        let missing = std::env::temp_dir().join("ffind_missing_lines_probe");
        assert_eq!(evaluator.count_lines(&missing), None);
    }

    #[test]
    fn test_count_lines_counts_text_and_flags_binary() {
        let mut evaluator = EntryEvaluator::new(filters(false, true));
        let path = std::env::temp_dir().join(format!("ffind_lines_probe_{}", std::process::id()));

        std::fs::write(&path, b"a\nb\n").unwrap();
        assert_eq!(evaluator.count_lines(&path), Some(2));

        std::fs::write(&path, b"a\0b\nc\n").unwrap();
        assert_eq!(evaluator.count_lines(&path), Some(0));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_parse_root_list_newline_and_crlf() {
        let roots = parse_root_list(b"alpha\r\n\nbeta\ngamma");
        assert_eq!(
            roots,
            vec![
                PathBuf::from("alpha"),
                PathBuf::from("beta"),
                PathBuf::from("gamma")
            ]
        );
    }

    #[test]
    fn test_parse_root_list_nul_keeps_newlines_in_names() {
        let roots = parse_root_list(b"one\0two\nline\0\0");
        assert_eq!(
            roots,
            vec![
                PathBuf::from("one"),
                PathBuf::from(OsString::from_vec(b"two\nline".to_vec()))
            ]
        );
    }

    #[test]
    fn test_parse_root_list_empty() {
        assert!(parse_root_list(b"").is_empty());
        assert!(parse_root_list(b"\n\r\n").is_empty());
    }

    #[test]
    fn test_ancestor_zero_inode_uses_canonical_fallback() {
        let root = AncestorNode {
            dev: 1,
            ino: 0,
            canonical: Some(PathBuf::from("/a").into_boxed_path()),
            parent: None,
        };
        assert!(!root.contains(1, 0, None));
        assert!(root.contains(1, 0, Some(Path::new("/a"))));
        assert!(!root.contains(1, 0, Some(Path::new("/b"))));
        assert!(!root.contains(1, 0, Some(Path::new("/a/sub"))));
    }

    #[test]
    fn test_ancestor_nonzero_inode_ignores_canonical() {
        let root = AncestorNode {
            dev: 1,
            ino: 42,
            canonical: None,
            parent: None,
        };
        assert!(root.contains(1, 42, None));
        assert!(!root.contains(1, 0, None));
        assert!(!root.contains(1, 43, Some(Path::new("/a"))));
    }

    #[test]
    fn test_smart_ignores_include_filesystem_metadata_dirs() {
        for name in [
            &b"lost+found"[..],
            b"$RECYCLE.BIN",
            b"$recycle.bin",
            b"System Volume Information",
            b"$Extend",
        ] {
            assert!(
                is_smart_ignored(name),
                "should ignore {:?}",
                String::from_utf8_lossy(name)
            );
        }
        assert!(!is_smart_ignored(b"src"));
        assert!(!is_smart_ignored(b"Recycle"));
    }
}
