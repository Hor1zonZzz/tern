//! Send Selection to Agent (⌥⌘L, Ctrl+Alt+Shift+L on PCs, and the text's
//! context menu).
//!
//! A file block's selected text, unsaved edits included,
//! goes into an agent block's prompt under its file's path and line range,
//! in a fenced block; from a git block's diff, the lines its text selection
//! covers or its gutter picked go as a patch of just those lines under the
//! file's path, the change and the lines on each side
//! ([`DiffSnippet`]).
//!
//! It is pasted the way Insert path types a path
//! ([`Session::paste_into`](crate::session::Session::paste_into)): omp and
//! the other agents read the paste into their composer's draft at the
//! caret, and nothing is submitted.
//!
//! The target is the session's only agent block; with several the picker
//! lists them, the one focused most recently first and highlighted, so ↵
//! sends there ([`super::super::picker::open_send`]). The agent block then
//! takes focus to finish the prompt. The window keeps the agent blocks in
//! the order they last had focus ([`note_focus`], each render).

use std::path::Path;

use super::FileRef;
use crate::{
	pathlink,
	plugins::ops::agents::{AgentScope, agents},
	session::{Pane, hosts},
	view::{
		Tern,
		git::diff::{self, DiffSnippet},
		picker, softkeys, stage,
	},
};

/// A selection on its way to an agent: what [`Snippet::prompt`] writes into
/// the agent's draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Snippet {
	/// A file block's text.
	File(FileSnippet),
	/// A whole file, by its path: what a person means by "send this file".
	Path(FileRef),
	/// A git diff's lines.
	Diff(DiffSnippet),
}

impl Snippet {
	/// The text pasted into an agent running in `cwd` on `host`.
	pub fn prompt(&self, host: hosts::HostId, cwd: &Path) -> String {
		match self {
			Self::File(s) => s.prompt(host, cwd),
			Self::Path(file) => {
				format!("{} ", shown(&file.path, file.host, host, cwd).display())
			},
			Self::Diff(s) => s.prompt(host, cwd),
		}
	}

	/// Whether it is a whole file, which the picker words as one.
	pub const fn is_path(&self) -> bool {
		matches!(self, Self::Path(_))
	}
}

/// A file block's selection on its way to an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSnippet {
	/// The file it is from.
	pub file:  FileRef,
	/// Its first line, 1-based.
	pub first: usize,
	/// Its last line, 1-based.
	pub last:  usize,
	/// The selected text as the editor holds it (unsaved edits included).
	pub text:  String,
}

impl FileSnippet {
	/// The text pasted into an agent running in `cwd` on `host`: the file's
	/// path ([`shown`]) with the line range, then the text in a fence the
	/// text cannot close, its language the file's extension, and a line
	/// break to go on writing after.
	pub fn prompt(&self, host: hosts::HostId, cwd: &Path) -> String {
		let path = shown(&self.file.path, self.file.host, host, cwd);
		let lines = if self.first == self.last {
			self.first.to_string()
		} else {
			format!("{}-{}", self.first, self.last)
		};
		let fence = fence(&self.text);
		let lang = self
			.file
			.path
			.extension()
			.and_then(|e| e.to_str())
			.map_or_default(str::to_ascii_lowercase);
		let close = if self.text.ends_with('\n') { "" } else { "\n" };
		format!("{}:{lines}\n{fence}{lang}\n{}{close}{fence}\n", path.display(), self.text)
	}
}

/// `path` on host `on` as an agent running in `cwd` on `host` reads it:
/// relative to `cwd` when under it on the same machine
/// ([`pathlink::below`]), else whole.
pub(crate) fn shown<'a>(
	path: &'a Path,
	on: hosts::HostId,
	host: hosts::HostId,
	cwd: &Path,
) -> &'a Path {
	(host == on)
		.then(|| pathlink::below(path, cwd))
		.flatten()
		.filter(|rel| !rel.as_os_str().is_empty())
		.unwrap_or(path)
}

/// A code fence `text` cannot close: a backtick more than its longest run
/// of them, three at least.
pub(crate) fn fence(text: &str) -> String {
	"`".repeat(longest_run(text, '`').max(2) + 1)
}

/// The longest run of `ch` in `text`.
fn longest_run(text: &str, ch: char) -> usize {
	let (mut best, mut run) = (0, 0);
	for c in text.chars() {
		run = if c == ch { run + 1 } else { 0 };
		best = best.max(run);
	}
	best
}

/// File block `id`'s selection as a [`FileSnippet`]: its primary selection
/// in the text it shows (code, source or rendered Markdown); `None` without
/// one, or for a file shown as anything but text.
pub fn snippet(app: &Tern, id: u64) -> Option<FileSnippet> {
	let block = app.session.pane(id).and_then(Pane::file)?;
	// A note is no file an agent could open.
	if !block.mode.is_text() || block.is_note() {
		return None;
	}
	let (selection, _) = super::file_handle(app, id)?
		.view(&app.ui)?
		.text_selection(&app.ui)?;
	let doc = app.files.doc_of_block(id)?.text.as_ref()?.borrow();
	let rope = &doc.text;
	let start = rope.floor_char(selection.start().min(rope.len()));
	let end = rope.floor_char(selection.end().min(rope.len()));
	if start >= end {
		return None;
	}
	let first = rope.byte_to_line(start);
	// A selection ending at a line's start ends on the line before it.
	let last = rope.byte_to_line(end);
	let last = if last > first && rope.line_to_byte(last) == end {
		last - 1
	} else {
		last
	};
	Some(FileSnippet {
		file:  block.file.clone(),
		first: first + 1,
		last:  last + 1,
		text:  rope.text(start..end).into_owned(),
	})
}

/// The focused block's selection: a file block's ([`snippet`]), or the
/// lines selected or picked in a git block's diff ([`diff::snippet`]).
fn selection(app: &Tern) -> Option<Snippet> {
	if let Some(id) = super::focused(app) {
		return snippet(app, id).map(Snippet::File);
	}
	let git = app.session.focused().filter(|p| p.git().is_some())?;
	diff::snippet(app, git.id).map(Snippet::Diff)
}

/// Whether the focused file block or git diff has a selection to send.
pub fn available(app: &Tern) -> bool {
	selection(app).is_some()
}

/// The agent blocks of the current session that run, the one focused most
/// recently first.
pub fn targets(app: &Tern) -> Vec<u64> {
	let mut ids: Vec<u64> = agents(&app.session, AgentScope { all_sessions: false })
		.filter(|pane| pane.alive())
		.map(|pane| pane.id)
		.collect();
	ids.sort_by_key(|id| {
		app.agents_seen
			.iter()
			.position(|seen| seen == id)
			.unwrap_or(usize::MAX)
	});
	ids
}

/// Keeps the agent blocks in the order they last had focus: the focused
/// pane, when it is one, goes first (each render).
pub fn note_focus(app: &mut Tern) {
	let Some(id) = app
		.session
		.focus_id()
		.filter(|&id| app.session.pane(id).is_some_and(Pane::is_agent))
	else {
		return;
	};
	if app.agents_seen.first() == Some(&id) {
		return;
	}
	app.agents_seen.retain(|&seen| seen != id);
	app.agents_seen.insert(0, id);
	let session = &app.session;
	app.agents_seen.retain(|&seen| session.pane(seen).is_some());
}

/// Sends the focused block's selection to an agent: the only one at once,
/// else the picker's choice. Without an agent block a toast says so.
pub fn send(app: &mut Tern) {
	let Some(snippet) = selection(app) else {
		return;
	};
	dispatch(app, snippet);
}

/// Sends `file`'s path to an agent's prompt (a file block's menu, a row of
/// the Files pane): the same hand-off as a selection, without the text.
pub fn send_file(app: &mut Tern, file: FileRef) {
	dispatch(app, Snippet::Path(file));
}

/// Hands `snippet` to the session's only agent block, else the picker's
/// choice; a toast says when there is none.
fn dispatch(app: &mut Tern, snippet: Snippet) {
	let targets = targets(app);
	match targets.as_slice() {
		[] => {
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("files_carly.file_send.no_agent_block_to_send_to"),
				&if snippet.is_path() {
					stencil_i18n::tr!(
						"files_carly.file_send.start_one_with_new_agent_block_then_send_the_file"
					)
				} else {
					stencil_i18n::tr!(
						"files_carly.file_send.start_one_with_new_agent_block_then_send_the_selection"
					)
				},
			);
		},
		[only] => deliver(app, *only, &snippet),
		_ => picker::open_send(app, snippet),
	}
}

/// Pastes `snippet` into agent block `pane`'s prompt and focuses it there to
/// type on, its composer open on a touch client too ([`softkeys::raise`]).
pub fn deliver(app: &mut Tern, pane: u64, snippet: &Snippet) {
	let Some(cwd) = app.session.pane(pane).map(|p| p.dir.path.clone()) else {
		return;
	};
	let text = snippet.prompt(hosts::host_of(pane), &cwd);
	match snippet {
		Snippet::File(s) => tracing::debug!(
			pane,
			path = %s.file.path.display(),
			first = s.first,
			last = s.last,
			"selection sent to an agent"
		),
		Snippet::Path(file) => {
			tracing::debug!(pane, path = %file.path.display(), "file sent to an agent");
		},
		Snippet::Diff(s) => tracing::debug!(
			pane,
			path = %s.file.path.display(),
			hunks = s.runs.len(),
			"diff selection sent to an agent"
		),
	}
	app.session.paste_into(pane, &text, Vec::new());
	app.session.focus(pane);
	softkeys::raise(app);
	app.render();
	stage::focus_grid(app);
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	fn snippet(path: &str, first: usize, last: usize, text: &str) -> FileSnippet {
		FileSnippet {
			file: FileRef { host: hosts::LOCAL, path: PathBuf::from(path) },
			first,
			last,
			text: text.to_owned(),
		}
	}

	#[test]
	fn prompts_name_the_file_and_lines_and_fence_the_text() {
		let s = snippet("/src/app/main.rs", 12, 14, "fn main() {\n\trun();\n}");
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/src/app")),
			"main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
		// Outside the agent's folder, or on another machine: the whole path.
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/elsewhere")),
			"/src/app/main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
		assert_eq!(
			s.prompt(hosts::LOCAL + 1, Path::new("/src/app")),
			"/src/app/main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
	}

	#[test]
	fn one_line_and_fences_inside_the_text() {
		let s = snippet("/notes/README.MD", 3, 3, "Use ```sh blocks```\n");
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/notes")),
			"README.MD:3\n````md\nUse ```sh blocks```\n````\n"
		);
	}

	/// On a tablet whose keyboard is down (the last press was on a diff or a
	/// file, not a field), a selection sent to a chat or quoted into it opens
	/// the chat's composer and gives it the keys, as on a desktop.
	#[test]
	#[cfg(native)]
	fn text_sent_to_a_chat_opens_its_composer_on_a_tablet() {
		use crate::{
			layout::Axis,
			session::{Session, tests::Played},
			settings::Settings,
			view::{composer, phone, surface},
		};

		let deliveries: [fn(&mut Tern, u64); 2] = [
			|app, chat| deliver(app, chat, &Snippet::File(snippet("/tmp/main.rs", 1, 1, "run();"))),
			|app, chat| composer::reply(app, chat, "> run();\n\n"),
		];
		// Whether the chat has focus, has the keys and shows its composer open.
		let outcomes = deliveries.map(|send| {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			app.ui.set_viewport(1180.0, 820.0, 1.0);
			phone::Script::Phone(None)
				.run(&mut app)
				.expect("the touch client");
			let chat = app.session.focus_id().expect("a pane");
			app.session.pane_mut(chat).expect("the chat").term =
				Some(surface::omp_chat(serde_json::json!({}), Played));
			app.session.split(Axis::Row);
			let mut now = 0.0;
			let mut settle = |app: &mut Tern| {
				for _ in 0..60 {
					now += 16.7;
					stencil_window::Doc::tick(app, now);
					stencil_window::update(app, now);
				}
			};
			let folded = |app: &Tern| {
				let docks = app.ui.query_all(".sf-dock.sf-folded");
				!docks.expect("selector").is_empty()
			};
			app.render();
			settle(&mut app);
			assert!(!softkeys::engaged(&app), "nothing is being typed in");
			assert!(folded(&app), "the chat beside the focused pane is folded");

			send(&mut app, chat);
			settle(&mut app);
			(
				app.session.focus_id() == Some(chat),
				composer::focused_grid(&app) == Some(chat),
				!folded(&app),
			)
		});
		assert_eq!(outcomes, [(true, true, true); 2], "sent, then quoted");
	}
}
