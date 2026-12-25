//! The desktop Repositories overview. A visible tab owns one worker stream;
//! traversal, Git reads and the lifetime of the watches stay off the UI thread.
//! Closing the stream stops further work; a synchronous Git call or watch
//! setup already in progress returns on the worker, never in the tab's drop.

use std::{
	fs,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering::Relaxed},
	},
	time::Duration,
};

use stencil_files::watch::RepoWatch;
use stencil_git::{GitConfig, Repo, read};
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Builder, Qos, Wake};
use stencil_vcs::{WorktreeSummary, git::GitRepo};

// A home directory or drive root must not turn the tab into a filesystem
// indexer. Scope folders themselves always get an enclosing-checkout lookup.
const WALK_ENTRIES: usize = 50_000;
const WALK_DEPTH: usize = 24;
const NESTED_CHECKOUTS: usize = 128;
// A worktree watch may itself use many inotify descriptors; do not keep one
// for every checkout in a large workspace. Refresh fills any coverage gaps.
const WATCHED_CHECKOUTS: usize = 8;

/// A checkout's visible status. Failed reads never stand in for clean status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Row {
	/// The canonical checkout root.
	pub path:    PathBuf,
	/// Branch and status counts, when readable.
	pub summary: Option<WorktreeSummary>,
	/// Known added and removed lines across staged and unstaged changes.
	pub stat:    Option<(u64, u64)>,
}

enum Update {
	Row(Row),
	Remove(PathBuf),
	Settled,
}

#[derive(Default)]
struct Control {
	refresh: AtomicBool,
	closed:  AtomicBool,
}

/// The visible tab's asynchronous discovery and status stream.
pub(super) struct Scan {
	folders: Vec<PathBuf>,
	scopes:  flume::Sender<Vec<PathBuf>>,
	rows:    Vec<Row>,
	updates: flume::Receiver<Update>,
	ready:   flume::Sender<()>,
	control: Arc<Control>,
	settled: bool,
}

impl Scan {
	/// Starts reading these folders on a worker; no filesystem work on the
	/// caller.
	pub(super) fn start(folders: Vec<PathBuf>, config: GitConfig, wake: Wake) -> Self {
		let (tx, updates) = flume::unbounded();
		let (scopes, scope) = flume::unbounded();
		let (ready, pending) = flume::bounded(1);
		let control = Arc::new(Control::default());
		let mut scan =
			Self { folders, scopes, rows: Vec::new(), updates, ready, control, settled: false };
		let mut folders = scan.folders.clone();
		let mut worker = Worker {
			config,
			wake,
			tx,
			ready: scan.ready.clone(),
			control: Arc::clone(&scan.control),
			entries: HashMap::default(),
		};
		if let Err(error) = Builder::new("tern-repositories", Qos::Utility).spawn(move || {
			worker.rescan(&folders);
			worker.emit(Update::Settled);
			while pending.recv().is_ok() && !worker.closed() {
				let next = scope.try_iter().last();
				let refresh = worker.control.refresh.swap(false, Relaxed);
				if next.is_some() || refresh {
					if let Some(next) = next {
						folders = next;
					}
					worker.rescan(&folders);
				}
				worker.read_changed();
			}
		}) {
			tracing::warn!(%error, "cannot start the repository overview worker");
			scan.settled = true;
		}
		scan
	}

	/// The window folders last given to the worker.
	pub(super) fn folders(&self) -> &[PathBuf] {
		&self.folders
	}

	/// Updates the scope without clearing the rows during the rescan.
	pub(super) fn set_folders(&mut self, folders: Vec<PathBuf>) {
		if self.scopes.send(folders.clone()).is_ok() {
			let _ = self.ready.try_send(());
		}
		self.folders = folders;
	}

	/// The latest result per checkout, in path order.
	pub(super) fn rows(&self) -> &[Row] {
		&self.rows
	}

	/// Whether the first scan has answered.
	pub(super) const fn settled(&self) -> bool {
		self.settled
	}

	/// Queue a fresh discovery and status pass without clearing visible rows.
	pub(super) fn refresh(&self) {
		self.control.refresh.store(true, Relaxed);
		let _ = self.ready.try_send(());
	}

	/// Apply pending updates on the UI thread. Paths are kept in stable order;
	/// the view chooses how to group clean, dirty and unreadable rows.
	pub(super) fn poll(&mut self) -> bool {
		let mut changed = false;
		loop {
			match self.updates.try_recv() {
				Ok(Update::Row(row)) => {
					match self.rows.binary_search_by(|old| old.path.cmp(&row.path)) {
						Ok(i) => self.rows[i] = row,
						Err(i) => self.rows.insert(i, row),
					}
					changed = true;
				},
				Ok(Update::Remove(path)) => {
					if let Ok(i) = self.rows.binary_search_by(|row| row.path.cmp(&path)) {
						self.rows.remove(i);
						changed = true;
					}
				},
				Ok(Update::Settled) => {
					changed |= !self.settled;
					self.settled = true;
				},
				Err(flume::TryRecvError::Disconnected) => {
					changed |= !self.settled;
					self.settled = true;
					break;
				},
				Err(flume::TryRecvError::Empty) => break,
			}
		}
		changed
	}
}

impl Drop for Scan {
	fn drop(&mut self) {
		self.control.closed.store(true, Relaxed);
		let _ = self.ready.try_send(());
	}
}

struct Entry {
	row:     Row,
	changed: Arc<AtomicBool>,
	watch:   Option<RepoWatch>,
}

impl Entry {
	fn watch(&mut self, ready: &flume::Sender<()>) {
		let changed = Arc::clone(&self.changed);
		let ready = ready.clone();
		// With a linked worktree this sees edits under the checkout; its index
		// and shared refs lie elsewhere and still need explicit refresh.
		self.watch = RepoWatch::worktree(&self.row.path, Duration::from_millis(150), move || {
			changed.store(true, Relaxed);
			let _ = ready.try_send(());
		})
		.ok()
		.filter(RepoWatch::live);
	}
}

struct Worker {
	config:  GitConfig,
	wake:    Wake,
	tx:      flume::Sender<Update>,
	ready:   flume::Sender<()>,
	control: Arc<Control>,
	entries: HashMap<PathBuf, Entry>,
}

impl Worker {
	fn closed(&self) -> bool {
		self.control.closed.load(Relaxed)
	}

	fn emit(&self, update: Update) {
		if !self.closed() && self.tx.send(update).is_ok() {
			self.wake.wake();
		}
	}

	fn rescan(&mut self, folders: &[PathBuf]) {
		let roots = discover(folders, &self.control.closed);
		if self.closed() {
			return;
		}
		// Retire missing roots and release their watches before installing any
		// new ones. Reuse live watches and rows across explicit refreshes.
		let known: HashSet<_> = roots.iter().map(|repo| repo.root()).collect();
		let mut removed = Vec::new();
		self.entries.retain(|path, entry| {
			if !known.contains(path.as_path()) {
				removed.push(Update::Remove(path.clone()));
				return false;
			}
			if entry.watch.as_ref().is_some_and(|watch| !watch.live()) {
				entry.watch = None;
			}
			true
		});
		for update in removed {
			self.emit(update);
		}
		let mut watch_slots = WATCHED_CHECKOUTS.saturating_sub(
			self
				.entries
				.values()
				.filter(|entry| entry.watch.is_some())
				.count(),
		);
		for repo in roots {
			if self.closed() {
				return;
			}
			let mut no_row = false;
			let entry = self
				.entries
				.entry(repo.root().to_owned())
				.or_insert_with(|| {
					no_row = true;
					Entry {
						row:     Row { path: repo.root().to_owned(), summary: None, stat: None },
						changed: Arc::new(AtomicBool::new(false)),
						watch:   None,
					}
				});
			if entry.watch.is_none() && watch_slots != 0 {
				// Cap attempts as well as successful watches: even a watch that
				// fails to cover a large tree can be expensive to set up.
				watch_slots -= 1;
				entry.watch(&self.ready);
			}
			// Attach before reading so an edit during the read queues a recheck.
			entry.changed.store(false, Relaxed);
			let Some(row) = read_row(&repo, &self.config, &self.control.closed) else {
				return;
			};
			if no_row || entry.row != row {
				entry.row = row.clone();
				self.emit(Update::Row(row));
			}
		}
	}

	fn read_changed(&mut self) {
		let closed = &self.control.closed;
		for entry in self.entries.values_mut() {
			if closed.load(Relaxed) {
				return;
			}
			if !entry.changed.swap(false, Relaxed) {
				continue;
			}
			let path = &entry.row.path;
			let row = match checkout(path) {
				Some(repo) => {
					let Some(row) = read_row(&repo, &self.config, closed) else {
						return;
					};
					row
				},
				None => Row { path: path.clone(), summary: None, stat: None },
			};
			if entry.row != row {
				entry.row = row.clone();
				if !closed.load(Relaxed) && self.tx.send(Update::Row(row)).is_ok() {
					self.wake.wake();
				}
			}
		}
	}
}

fn discover(folders: &[PathBuf], closed: &AtomicBool) -> Vec<GitRepo> {
	let mut walk =
		Walk { closed, dirs: HashSet::default(), roots: HashSet::default(), repos: Vec::new() };
	let mut scopes = HashSet::default();
	for folder in folders {
		if closed.load(Relaxed) {
			return walk.repos;
		}
		let Ok(folder) = dunce::canonicalize(folder) else {
			continue;
		};
		if !folder.is_dir()
			|| folder
				.ancestors()
				.any(|dir| git_entry(dir) || git_admin(dir))
			|| !scopes.insert(folder.clone())
		{
			continue;
		}
		if let Ok(Some(repo)) = GitRepo::discover(&folder) {
			walk.add(repo);
		}
	}
	let mut scopes: Vec<_> = scopes.into_iter().collect();
	// Scan more specific scopes first, so a broad parent never uses up the
	// budget of an explicitly open child. The shared seen set avoids repeats.
	scopes.sort_unstable_by(|a, b| {
		b.components()
			.count()
			.cmp(&a.components().count())
			.then_with(|| a.cmp(b))
	});
	let mut budget = WALK_ENTRIES;
	let repos = walk.repos.len().saturating_add(NESTED_CHECKOUTS);
	for (i, scope) in scopes.iter().enumerate() {
		if walk.done(repos) || budget == 0 {
			break;
		}
		let share = budget / (scopes.len() - i);
		let mut remaining = share;
		walk.dir(scope, 0, &mut remaining, repos);
		budget -= share - remaining;
	}
	walk.repos
}

struct Walk<'a> {
	closed: &'a AtomicBool,
	dirs:   HashSet<PathBuf>,
	roots:  HashSet<PathBuf>,
	repos:  Vec<GitRepo>,
}

impl Walk<'_> {
	fn done(&self, repos: usize) -> bool {
		self.closed.load(Relaxed) || self.repos.len() == repos
	}

	fn add(&mut self, repo: GitRepo) {
		if self.roots.insert(repo.root().to_owned()) {
			self.repos.push(repo);
		}
	}

	fn dir(&mut self, dir: &Path, depth: usize, budget: &mut usize, repos: usize) {
		if self.done(repos) || !self.dirs.insert(dir.to_owned()) || git_admin(dir) {
			return;
		}
		if !self.roots.contains(dir) && fs::symlink_metadata(dir.join(".git")).is_ok() {
			if let Some(repo) = checkout(dir) {
				self.add(repo);
			}
		}
		if *budget == 0 || depth == WALK_DEPTH || self.done(repos) {
			return;
		}
		let Ok(entries) = fs::read_dir(dir) else {
			return;
		};
		for entry in entries {
			if *budget == 0 || self.done(repos) {
				return;
			}
			*budget -= 1;
			let Ok(entry) = entry else { continue };
			if physical_dir(&entry) && !entry.file_name().eq_ignore_ascii_case(".git") {
				self.dir(&entry.path(), depth + 1, budget, repos);
			}
		}
	}
}

fn checkout(path: &Path) -> Option<GitRepo> {
	GitRepo::discover(path)
		.ok()
		.flatten()
		.filter(|repo| repo.root() == path)
}

fn git_entry(path: &Path) -> bool {
	path
		.file_name()
		.is_some_and(|name| name.eq_ignore_ascii_case(".git"))
}

/// Git metadata stored outside `.git` (bare, separate git dir, worktree admin).
fn git_admin(path: &Path) -> bool {
	path.join("HEAD").is_file()
		&& (path.join("commondir").is_file()
			|| (path.join("objects").is_dir()
				&& (path.join("refs").is_dir() || path.join("reftable").is_dir())))
}

fn physical_dir(entry: &fs::DirEntry) -> bool {
	if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
		return false;
	}
	// Junctions and other reparse points are traversal boundaries too.
	#[cfg(windows)]
	{
		use std::os::windows::fs::MetadataExt as _;
		const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
		entry
			.metadata()
			.is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
	}
	#[cfg(not(windows))]
	{
		true
	}
}

fn read_row(git: &GitRepo, config: &GitConfig, closed: &AtomicBool) -> Option<Row> {
	if closed.load(Relaxed) {
		return None;
	}
	let path = git.root();
	let summary = git.summary().ok();
	if closed.load(Relaxed) {
		return None;
	}
	let stat = summary.as_ref().and_then(|summary| {
		if summary.modified == 0
			&& summary.staged == 0
			&& summary.untracked == 0
			&& summary.conflicted == 0
		{
			return Some((0, 0));
		}
		let repo = Repo { root: path.to_owned(), config: config.clone() };
		let (working, _) = read::status(&repo).ok()?;
		if !working.is_dirty() {
			return Some((0, 0));
		}
		// Count each side relative to its own baseline (HEAD/index), just
		// like Changes. Binary files and capped untracked inputs lack counts.
		working
			.files
			.iter()
			.flat_map(|file| [file.staged_stat, file.unstaged_stat])
			.flatten()
			.fold(None, |sum, (add, del)| {
				let (adds, dels) = sum.unwrap_or_default();
				Some((adds + u64::from(add), dels + u64::from(del)))
			})
	});
	(!closed.load(Relaxed)).then(|| Row { path: path.to_owned(), summary, stat })
}

#[cfg(test)]
mod tests {
	use std::{process::Command, time::Instant};

	use super::*;

	fn git(path: &Path, args: &[&str]) -> String {
		let mut command = Command::new("git");
		for name in stencil_vcs::git::AMBIENT_OVERRIDES {
			command.env_remove(name);
		}
		let output = command
			.current_dir(path)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_CONFIG_GLOBAL", "")
			.args([
				"-c",
				"user.name=Repository Scan",
				"-c",
				"user.email=scan@example.invalid",
				"-c",
				"commit.gpgsign=false",
				"-c",
				"core.autocrlf=false",
			])
			.args(args)
			.output()
			.unwrap();
		assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	fn init(path: &Path, ignore: &str) {
		fs::create_dir_all(path).unwrap();
		git(path, &["init", "--initial-branch=main"]);
		fs::write(path.join(".gitignore"), ignore).unwrap();
		fs::write(path.join("tracked"), "old\nkept\n").unwrap();
		git(path, &["add", "--", "tracked", ".gitignore"]);
		git(path, &["commit", "-m", "base"]);
	}

	fn start(folders: Vec<PathBuf>) -> (Scan, flume::Receiver<()>) {
		let (tx, wake) = flume::bounded(1);
		(Scan::start(folders, GitConfig::default(), Wake::Channel(tx)), wake)
	}

	fn until(scan: &mut Scan, wake: &flume::Receiver<()>, ready: impl Fn(&Scan) -> bool) {
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			scan.poll();
			if ready(scan) {
				return;
			}
			wake
				.recv_deadline(deadline)
				.expect("repository worker did not report the expected rows");
		}
	}

	#[test]
	fn finds_ignored_nested_checkout_beside_enclosing_checkout_and_counts_both_sides() {
		let temp = tempfile::tempdir().unwrap();
		let outer = dunce::canonicalize(temp.path()).unwrap();
		init(&outer, "projects/\n");
		let scope = outer.join("projects");
		let inner = scope.join("inner");
		init(&inner, "");
		fs::write(inner.join("tracked"), "staged\nkept\n").unwrap();
		git(&inner, &["add", "--", "tracked"]);
		fs::write(inner.join("tracked"), "staged\nunstaged\n").unwrap();
		fs::write(inner.join("new"), "new\nlast line without newline").unwrap();

		let (mut scan, wake) = start(vec![scope]);
		until(&mut scan, &wake, Scan::settled);

		let [parent, child] = scan.rows() else {
			panic!("expected both checkouts: {:?}", scan.rows())
		};
		assert_eq!(parent.path, outer);
		let clean = parent.summary.as_ref().unwrap();
		assert_eq!(clean.branch.as_deref(), Some("main"));
		assert_eq!((clean.staged, clean.modified, clean.untracked, clean.conflicted), (0, 0, 0, 0));
		assert_eq!(parent.stat, Some((0, 0)));
		assert_eq!(child.path, inner);
		let dirty = child.summary.as_ref().unwrap();
		assert_eq!((dirty.staged, dirty.modified, dirty.untracked), (1, 1, 1));
		assert_eq!(child.stat, Some((4, 2)));
	}

	#[test]
	fn linked_worktree_is_distinct_detached_and_overlapping_scopes_deduplicate() {
		let temp = tempfile::tempdir().unwrap();
		let root = dunce::canonicalize(temp.path()).unwrap();
		let primary = root.join("primary");
		let linked = root.join("linked");
		init(&primary, "");
		git(&primary, &["worktree", "add", "--detach", "../linked"]);
		let commit = git(&primary, &["rev-parse", "HEAD"]);
		let admin = primary.join(".git");
		init(&admin.join("hidden-checkout"), "");
		let mut scopes = vec![root.clone(), primary.clone(), linked.clone(), admin];
		#[cfg(unix)]
		{
			let alias = root.join("linked-alias");
			std::os::unix::fs::symlink(&linked, &alias).unwrap();
			std::os::unix::fs::symlink(&root, linked.join("loop")).unwrap();
			scopes.push(alias);
		}
		#[cfg(not(unix))]
		scopes.push(linked.clone());
		let (mut scan, wake) = start(scopes);
		until(&mut scan, &wake, Scan::settled);

		let [detached, main] = scan.rows() else {
			panic!("expected two worktrees: {:?}", scan.rows())
		};
		assert_eq!(main.path, primary);
		assert_eq!(detached.path, linked);
		let head = detached.summary.as_ref().unwrap();
		assert_eq!(head.branch, None);
		assert_eq!(head.commit.as_deref(), Some(commit.as_str()));
	}

	#[test]
	fn a_watched_checkout_moves_between_clean_and_dirty_without_refresh() {
		let temp = tempfile::tempdir().unwrap();
		let path = dunce::canonicalize(temp.path()).unwrap();
		init(&path, "");
		let (mut scan, wake) = start(vec![path.clone()]);
		until(&mut scan, &wake, Scan::settled);

		fs::write(path.join("tracked"), "new\nkept\nextra\n").unwrap();
		until(&mut scan, &wake, |scan| scan.rows()[0].stat == Some((2, 1)));

		git(&path, &["commit", "-am", "Save changes"]);
		until(&mut scan, &wake, |scan| scan.rows()[0].stat == Some((0, 0)));
		assert_eq!(scan.rows()[0].summary.as_ref().unwrap().modified, 0);
	}

	#[test]
	fn refresh_discovers_new_checkout_and_reports_local_upstream_divergence() {
		let temp = tempfile::tempdir().unwrap();
		let folder = dunce::canonicalize(temp.path()).unwrap();
		let (mut scan, wake) = start(vec![folder.clone()]);
		until(&mut scan, &wake, Scan::settled);
		assert!(scan.rows().is_empty());

		let path = folder.join("cloned");
		init(&path, "");
		git(&path, &["checkout", "--detach"]);
		git(&path, &["commit", "--allow-empty", "-m", "upstream only"]);
		let upstream_oid = git(&path, &["rev-parse", "HEAD"]);
		git(&path, &["checkout", "main"]);
		git(&path, &["commit", "--allow-empty", "-m", "local only"]);
		git(&path, &["remote", "add", "origin", "."]);
		git(&path, &["update-ref", "refs/remotes/origin/main", &upstream_oid]);
		git(&path, &["branch", "--set-upstream-to", "origin/main"]);
		scan.refresh();
		until(&mut scan, &wake, |scan| !scan.rows().is_empty());

		let [row] = scan.rows() else {
			panic!("expected one checkout: {:?}", scan.rows())
		};
		let summary = row.summary.as_ref().unwrap();
		assert_eq!(summary.branch.as_deref(), Some("main"));
		assert_eq!(summary.upstream.as_deref(), Some("origin/main"));
		assert_eq!((summary.ahead, summary.behind), (1, 1));
		assert_eq!(row.stat, Some((0, 0)));

		fs::remove_dir_all(path.join(".git")).unwrap();
		scan.refresh();
		until(&mut scan, &wake, |scan| scan.rows().is_empty());
	}
}
