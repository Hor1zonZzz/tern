//! Viewer tokens: each lets its holder watch one session through `tern web
//! serve`, and is revoked on its own.
//!
//! `tern web viewer add NAME SESSION` makes one and prints it once,
//! `tern web viewer list` lists them and `tern web viewer revoke NAME` ends
//! one. They live in `web-viewers.json` in Tern's config directory, only their
//! SHA-256 digests kept, and name their session by its website data key
//! (`crate::session::attach::SavedSpace::key`): random, kept across restarts
//! and renames, and never another session's, as an id could be once the
//! daemon's state is lost.
//!
//! A running server reads the file again for each connection and watches it
//! ([`Viewers`]), so a token revoked closes the connections it opened. A file
//! that does not read admits nobody.

use std::{
	fs,
	io::{self, Write as _},
	path::{Path, PathBuf},
	process::ExitCode,
	sync::Arc,
	time::Duration,
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stencil_encoding::hex;
use stencil_os::watch::FileWatch;
use stencil_trace::{errln, outln};
use tokio::sync::Notify;

use crate::daemon::script::Script;

/// The viewer tokens' file in Tern's config directory.
const FILE: &str = "web-viewers.json";
/// How long the file's changes settle before the server reads it again.
const SETTLE: Duration = Duration::from_millis(50);

/// One viewer's token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Grant {
	/// What its owner calls the viewer.
	pub(super) name:    String,
	/// The website data key of the session it watches.
	pub(super) session: String,
	/// What the session was called when the token was made.
	label:              String,
	/// The token's [`digest`].
	token:              String,
}

/// The SHA-256 of `token`, in hex: what the file keeps of it.
fn digest(token: &str) -> String {
	hex::encode(&Sha256::digest(token.as_bytes()))
}

/// The tokens in `path` (none without the file).
///
/// # Errors
/// When the file does not read.
fn read(path: &Path) -> io::Result<Vec<Grant>> {
	match fs::read(path) {
		Ok(json) => Ok(serde_json::from_slice(&json)?),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
		Err(error) => Err(error),
	}
}

/// Edits the tokens in `path`, one edit at a time across processes, so none
/// brings back a token another just revoked.
///
/// # Errors
/// When `edit` fails, or the file cannot be read or replaced.
fn update<T>(path: &Path, edit: impl FnOnce(&mut Vec<Grant>) -> io::Result<T>) -> io::Result<T> {
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	let lock = stencil_os::fs::private_files()
		.write(true)
		.create(true)
		.truncate(false)
		.open(path.with_added_extension("lock"))?;
	lock.lock()?;
	let mut grants = read(path)?;
	let done = edit(&mut grants)?;
	let next = path.with_added_extension("new");
	let mut file = stencil_os::fs::private_files()
		.write(true)
		.create(true)
		.truncate(true)
		.open(&next)?;
	serde_json::to_writer_pretty(&mut file, &grants)?;
	file.flush()?;
	file.sync_all()?;
	drop(file);
	fs::rename(&next, path)?;
	Ok(done)
}

/// The tokens as a running server holds them.
struct Held {
	/// Their file.
	path:    PathBuf,
	/// As last read.
	grants:  Mutex<Vec<Grant>>,
	/// Wakes the viewers' connections once they were read again.
	changed: Notify,
}

impl Held {
	/// Reads the file again.
	fn reload(&self) {
		// Read under the lock: an older read never replaces a newer one.
		let mut grants = self.grants.lock();
		*grants = read(&self.path).unwrap_or_else(|error| {
			tracing::warn!(path = %self.path.display(), %error, "cannot read the viewer tokens");
			Vec::new()
		});
		drop(grants);
		self.changed.notify_waiters();
	}
}

/// The viewer tokens a server admits, following their file.
pub(super) struct Viewers {
	/// The tokens.
	held:   Arc<Held>,
	/// Reads them again as the file changes.
	_watch: FileWatch,
}

impl Viewers {
	/// The viewer tokens in Tern's config directory.
	///
	/// # Errors
	/// When there is none or the file cannot be watched: a token could not be
	/// revoked then.
	pub(super) fn follow() -> io::Result<Self> {
		Self::follow_in(file()?)
	}

	/// [`Self::follow`] for the file `path`.
	fn follow_in(path: PathBuf) -> io::Result<Self> {
		let held = Arc::new(Held { path, grants: Mutex::new(Vec::new()), changed: Notify::new() });
		let read = Arc::clone(&held);
		let watch = stencil_os::watch::files(SETTLE, move |_| read.reload())?;
		watch.add(&held.path);
		Ok(Self { held, _watch: watch })
	}

	/// The grant whose token is `given`, as the file has it now.
	pub(super) fn admit(&self, given: &str) -> Option<Grant> {
		self.held.reload();
		let given = digest(given);
		self
			.held
			.grants
			.lock()
			.iter()
			.find(|grant| grant.token == given)
			.cloned()
	}

	/// Resolves once `grant` is revoked.
	pub(super) async fn revoked(&self, grant: &Grant) {
		loop {
			let changed = self.held.changed.notified();
			tokio::pin!(changed);
			changed.as_mut().enable();
			if !self.held.grants.lock().contains(grant) {
				return;
			}
			changed.await;
		}
	}
}

/// Where the viewer tokens are.
fn file() -> io::Result<PathBuf> {
	crate::settings::config_dir()
		.map(|dir| dir.join(FILE))
		.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config directory"))
}

/// Makes a token named `name` for session `label` of key `session` in `path`:
/// the token.
fn add(path: &Path, name: &str, session: String, label: String) -> io::Result<String> {
	let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
	if name.trim().is_empty() || name.contains(char::is_control) {
		return Err(invalid(String::from("a viewer needs a name")));
	}
	let mut bytes = [0; 32];
	getrandom::fill(&mut bytes).map_err(io::Error::other)?;
	let token = hex::encode(&bytes);
	let grant = Grant { name: name.to_owned(), session, label, token: digest(&token) };
	update(path, |grants| {
		if grants.iter().any(|kept| kept.name == name) {
			return Err(invalid(format!("a viewer is already called `{name}`; revoke it first")));
		}
		grants.push(grant);
		Ok(())
	})?;
	Ok(token)
}

/// Revokes the token named `name` in `path`.
fn revoke(path: &Path, name: &str) -> io::Result<()> {
	update(path, |grants| {
		let before = grants.len();
		grants.retain(|grant| grant.name != name);
		if grants.len() == before {
			let why = format!("no viewer is called `{name}`");
			return Err(io::Error::new(io::ErrorKind::NotFound, why));
		}
		Ok(())
	})
}

/// `tern web viewer …`.
pub(super) fn main(args: &[String]) -> ExitCode {
	let args: Vec<&str> = args.iter().map(String::as_str).collect();
	let done = match args.as_slice() {
		["add", name, session] => add_main(name, session),
		["list"] => file().and_then(|path| read(&path)).map(|grants| {
			for grant in grants {
				outln!("{}\t{}", grant.name, grant.label);
			}
		}),
		["revoke", name] => file().and_then(|path| revoke(&path, name)),
		_ => {
			errln!("{}", super::usage());
			return ExitCode::from(2);
		},
	};
	match done {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			errln!("tern web viewer: {error}");
			ExitCode::FAILURE
		},
	}
}

/// `tern web viewer add NAME SESSION`: prints the token as JSON, and on
/// standard error how to use it.
fn add_main(name: &str, spec: &str) -> io::Result<()> {
	let socket = crate::daemon::socket_path()
		.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no directory for the socket"))?;
	let (session, label) = Script::shareable(&socket, spec)?;
	let token = add(&file()?, name, session, label.clone())?;
	outln!("{}", serde_json::json!({ "name": name, "session": label, "token": token }));
	errln!(
		"{name} can watch {label} at the address `tern web serve` listens on, with \
		 /?token={token}\nThis token is not shown again; `tern web viewer revoke {name}` ends it."
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_token_admits_until_it_is_revoked_and_the_others_stay() {
		let dir = tempfile::tempdir().expect("a directory");
		let path = dir.path().join("sub/viewers.json");
		let alice = add(&path, "alice", String::from("k1"), String::from("work")).expect("added");
		let bob = add(&path, "bob", String::from("k2"), String::from("play")).expect("added");
		assert!(add(&path, "bob", String::from("k1"), String::from("work")).is_err(), "taken");
		let kept = fs::read_to_string(&path).expect("the file");
		assert!(!kept.contains(&alice) && !kept.contains(&bob), "only digests are kept");

		let viewers = Viewers::follow_in(path.clone()).expect("watched");
		assert_eq!(viewers.admit(&alice).expect("alice").session, "k1");
		assert!(viewers.admit("").is_none());
		assert!(viewers.admit(&digest(&alice)).is_none(), "the file's digest is no token");
		revoke(&path, "alice").expect("revoked");
		assert!(revoke(&path, "alice").is_err(), "gone already");
		assert!(viewers.admit(&alice).is_none());
		assert_eq!(viewers.admit(&bob).expect("bob").session, "k2");
		fs::write(&path, "[{").expect("written");
		assert!(viewers.admit(&bob).is_none(), "a broken file admits nobody");
	}
}
