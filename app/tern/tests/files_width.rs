//! Files pane layout and scrolling in a headless window.

use stencil_harness::{Session, Viewport};
use tern::{
	filetree::FilesTab,
	view::{Tern, quicklook},
};

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// A fresh window `name`, `width` px wide (device scale 1), with the Files
/// pane open on a small tree of its own.
///
/// The pane is pinned to the tree (`files root`) rather than following the
/// block's shell into it (`files fixture`), which waits for the shell to
/// report its directory: a login shell without Tern's integration (macOS's
/// bash 3.2, CI's runners' login shell) never does.
fn files(name: &str, width: f32) -> Session<Tern> {
	let mut session = window(name, width);
	// The session's own scratch directory: no other session sees it.
	let tree = tern::session::scratch_dir().join(name);
	for rel in ["src/main.rs", "docs/guide.md", "Cargo.toml", "README.md"] {
		let path = tree.join(rel);
		std::fs::create_dir_all(path.parent().expect("a folder")).expect("the tree's folders");
		std::fs::write(path, "").expect("the tree's files");
	}
	for line in ["ready", &format!("files root {}", tree.display()), "files wait"] {
		run(&mut session, line);
	}
	session
}

/// Opens an isolated headless window before choosing the Files pane's root.
fn window(name: &str, width: f32) -> Session<Tern> {
	window_in(name, width, &std::env::temp_dir())
}

fn window_in(name: &str, width: f32, dir: &std::path::Path) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width, height: 700.0, scale: 1.0 };
	session
		.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
		.expect("tern boots");
	session
}

/// Whether the pane floats over the stage (`html.ft-over`).
fn floats(session: &mut Session<Tern>) -> bool {
	let ui = &session.app().ui;
	ui.has_class(ui.root(), "ft-over")
}

#[test]
fn virtual_rows_keep_each_icon_and_name_on_one_line() {
	let mut session = files("files-row-layout", 1280.0);
	let ui = &session.app().ui;
	let rows = ui.query_all(".ft-body .ft-row").unwrap();
	let [first, second, ..] = rows.as_slice() else {
		panic!("expected multiple file rows")
	};
	let row = ui.rect_now(*first).raw();
	let next = ui.rect_now(*second).raw();
	let part = |selector| {
		ui.rect_now(ui.query_all_in(*first, selector).unwrap()[0])
			.raw()
	};
	let icon = part(".ft-ic");
	let name = part(".lbl");
	assert!(row.h > 0.0 && row.bottom() <= next.y, "{row:?} overlaps {next:?}");
	assert!(icon.w > 0.0 && icon.right() <= name.x && name.w > 0.0, "{icon:?}, {name:?}");
	assert!(name.y <= icon.center().y && icon.center().y <= name.bottom(), "{icon:?}, {name:?}");
}

#[test]
fn scrolling_past_files_does_not_open_a_preview_for_each_row() {
	let mut session = files("files-scroll-preview", 1280.0);
	run(&mut session, "files model 10000");
	run(&mut session, "hover \".ft-row[data-name='file000_000006.rs']\"");
	run(&mut session, "wait 500");
	assert!(quicklook::row_card(session.app()).is_some(), "resting opens the preview");
	for _ in 0..4 {
		run(&mut session, "wheel 0 48");
		run(&mut session, "wait 30");
		assert!(quicklook::row_card(session.app()).is_none(), "the wheel dismissed the preview");
	}
	run(&mut session, "hover \".ft-row[data-name='file000_000017.rs']\"");
	run(&mut session, "wait 500");
	let (_, file) = quicklook::row_card(session.app()).expect("a new rest opens the new file");
	assert!(file.path.ends_with("file000_000017.rs"));
}

#[test]
fn widening_a_narrow_window_docks_the_pane() {
	let mut session = files("files-widen", 700.0);
	assert!(floats(&mut session), "a 700px window is narrow");
	run(&mut session, "size 1280 700");
	run(&mut session, "wait 50");
	assert!(!floats(&mut session), "a 1280px window has room for it beside the stage");
}

#[test]
fn narrowing_a_wide_window_floats_the_pane() {
	let mut session = files("files-narrow-down", 1280.0);
	assert!(!floats(&mut session));
	run(&mut session, "size 700 700");
	run(&mut session, "wait 50");
	assert!(floats(&mut session), "a 700px window is narrow");
}

#[test]
fn repositories_put_dirty_checkouts_first_and_reuse_their_git_blocks() {
	let start = tempfile::tempdir().unwrap();
	let mut session = window_in("files-repositories", 1280.0, start.path());
	for line in [
		"ready",
		"files fixture repos",
		"click .ft-title",
		"wait 400",
		"click \".ft-views .ft-view:last-child\"",
		"files wait",
	] {
		run(&mut session, line);
	}
	let visible_rows = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		ui.query_all(".ft-repos-row")
			.unwrap()
			.into_iter()
			.filter(|&row| ui.rendered(row))
			.map(|row| ui.text_content(row))
			.collect::<Vec<_>>()
	};
	let [api, web]: [String; 2] = visible_rows(&mut session)
		.try_into()
		.expect("two dirty checkouts");
	for text in ["api", "feature/api", "↑1", "↓1", "+2", "−1"] {
		assert!(api.contains(text), "{text:?} missing from {api:?}");
	}
	assert!(web.contains("web"), "{web:?}");
	assert!(!web.contains("+0"), "binary changes do not have line counts: {web:?}");

	run(&mut session, "click .ft-repos-fold");
	let rows = visible_rows(&mut session);
	assert_eq!(rows.len(), 4);
	assert!(rows[2].contains("tern-files-repos"));
	assert!(rows[3].contains("docs"));
	run(&mut session, "click .ft-repos-fold");

	let original = session.app().session.focus_id().unwrap();
	run(&mut session, "click \".ft-repos-lane:first-child .ft-repos-row:first-child\"");
	run(&mut session, "git wait");
	let git = session.app().session.focused().unwrap();
	assert!(git.git().unwrap().root.ends_with("api"));
	let git_id = git.id;
	session.app().session.focus(original);
	session.app().render();
	run(&mut session, "files wait");
	run(&mut session, "click \".ft-repos-lane:first-child .ft-repos-row:first-child\"");
	assert_eq!(session.app().session.focus_id(), Some(git_id));
}

#[test]
fn the_side_tabs_switcher_stands_beside_hide_and_leaves_the_name_room() {
	let mut session = window("files-side-room", 1280.0);
	for line in [
		"ready",
		"layout studio",
		"tabs vertical",
		"git open fixture",
		"files show",
		"files width 280",
	] {
		run(&mut session, line);
	}
	let mut at = Vec::new();
	for index in [2, 3, 1] {
		run(&mut session, &format!("click \".ft-fv:not(.out) .fv-b:nth-child({index})\""));
		run(&mut session, "wait 300");
		let ui = &session.app().ui;
		let rect = |selector: &str| ui.rect_now(ui.query_all(selector).unwrap()[0]).raw();
		let (views, hide) = (rect(".ft-fv"), rect(".ft-hide"));
		let gap = hide.x - (views.x + views.w);
		assert!((0.0..=8.0).contains(&gap), "view {index}: {gap}px before Hide");
		at.push(views.x);
		// The pointer is in the pane, so the Files tab shows its tools.
		if index == 1 {
			let more = rect(".ft-tools > .ft-rv:not(.ft-opt)");
			let room = more.x - rect(".ft-name").x;
			assert!(more.x + more.w <= views.x, "More stands before the views");
			assert!(room >= 56.0, "{room}px for the folder name");
		}
	}
	assert!(at.iter().all(|x| (x - at[0]).abs() < 0.5), "the views moved: {at:?}");
}

#[test]
fn side_tabs_keep_the_files_view_when_the_switcher_moves_to_the_dropdown() {
	let mut session = window("files-side-views", 1280.0);
	for line in [
		"ready",
		"layout studio",
		"tabs vertical",
		"git open fixture",
		"files show",
		"files width 320",
	] {
		run(&mut session, line);
	}
	let ui = &session.app().ui;
	let buttons = ui.query_all(".ft-fv .fv-b").unwrap();
	let &[files, changes, refs, _repositories] = buttons.as_slice() else {
		panic!("expected the four view buttons");
	};
	let [files, changes, refs] = [files, changes, refs].map(|n| ui.rect_now(n).raw().center());
	for (index, tab, point) in
		[(2, FilesTab::Changes, changes), (3, FilesTab::Refs, refs), (1, FilesTab::Files, files)]
	{
		run(&mut session, &format!("click {} {}", point.x, point.y));
		assert_eq!(session.app().session.files.tab, tab);
		let pressed = format!(".ft-fv:not(.out) .fv-b:nth-child({index})[aria-pressed=true]");
		assert_eq!(session.app().ui.query_all(&pressed).unwrap().len(), 1);
	}

	run(&mut session, "files width 180");
	run(&mut session, "click .ft-title");
	run(&mut session, "wait 400");
	run(&mut session, "click \".ft-views .ft-view:nth-child(2)\"");
	assert_eq!(session.app().session.files.tab, FilesTab::Changes);

	run(&mut session, "files width 320");
	let selected = ".ft-fv:not(.out) .fv-b:nth-child(2)[aria-pressed=true]";
	assert_eq!(session.app().ui.query_all(selected).unwrap().len(), 1);
	run(&mut session, &format!("click \"{selected}\""));
	assert!(!tern::view::files::is_open(session.app()), "clicking the active view hides Files");
	run(&mut session, "files show");

	let app = session.app();
	app.session.settings.file_tree.view_tabs = false;
	app.render();
	run(&mut session, "wait 50");
	run(&mut session, "click .ft-title");
	run(&mut session, "wait 400");
	run(&mut session, "click \".ft-views .ft-view:nth-child(3)\"");
	assert_eq!(session.app().session.files.tab, FilesTab::Refs);
}
