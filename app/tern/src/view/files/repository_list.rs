//! The desktop Files pane's window-wide checkout list.

use std::{
	borrow::Cow,
	ffi::OsStr,
	path::{MAIN_SEPARATOR, Path, PathBuf},
};

use stencil_i18n::tr;
use stencil_kit::rail::{self, Drag, Hit};
use stencil_ui::{Document, Event, EventKind, NodeId, PointerButton, Sheet, sheet, ui};
use tern_icons::Icon;

use super::repository_scan::Row;
use crate::session::display_path;

const SHEET: Sheet = sheet!("../../../styles/files-repositories.css", rail);

/// The view's name in the Files pane's switchers.
pub(super) fn label() -> Cow<'static, str> {
	tr!("files_carly.repository_list.repositories")
}

/// What a checkout's row asks the list to do.
#[derive(Clone)]
enum RowAction {
	Focus(PathBuf),
	Open(PathBuf),
}

/// The checkout whose row last took keyboard focus.
struct FocusedRow(PathBuf);

#[derive(Clone, Copy, Default)]
struct Parts {
	scroll:  NodeId,
	content: NodeId,
	rail:    NodeId,
	fold:    NodeId,
}

/// Builds the empty list in its tab body and wires its rows and scrollbar.
pub(super) fn mount(doc: &mut Document, host: NodeId) {
	stencil_kit::add_sheets(doc, &[SHEET]);
	let parts = render(doc, host, &[], false);
	doc.set_state(host, parts);
	doc.on_action(host, move |doc, action: &RowAction| {
		match action {
			RowAction::Focus(path) => doc.set_state(host, FocusedRow(path.clone())),
			RowAction::Open(path) => {
				let path = path.clone();
				crate::view::defer(doc, move |app| super::open_repository(app, &path));
			},
		}
		true
	});
	rail::install(doc, parts.rail, None);
	for node in [parts.scroll, parts.content] {
		doc.observe_size(node, move |doc, _, _| sync_rail(doc, parts));
	}
	doc.on(parts.scroll, EventKind::Scroll, move |doc, _| sync_rail(doc, parts));
	doc.on(parts.rail, EventKind::PointerDown, move |doc, ev| {
		if ev.button != PointerButton::Primary {
			return;
		}
		if let Some(hit) = rail::press(doc, parts.rail, ev) {
			ev.prevent();
			ev.stop();
			if let Hit::Track(y) = hit {
				let height = doc.client_size(parts.scroll).h;
				let top = doc.node(parts.scroll).scroll.y;
				let page = if (y as f32) < top { -height } else { height };
				doc.set_scroll(parts.scroll, 0.0, top + page);
			}
		}
	});
	doc.on(parts.rail, EventKind::PointerMove, move |doc, ev| {
		if let Some(Drag::Thumb(top)) = rail::drag(doc, parts.rail, ev) {
			doc.set_scroll(parts.scroll, 0.0, top as f32);
		}
	});
	for kind in [EventKind::PointerUp, EventKind::PointerCancel] {
		doc.on(parts.rail, kind, move |doc, _| {
			rail::release(doc, parts.rail);
		});
	}
}

/// Shows the scan's latest `rows`; `settled` once its first pass answered.
pub(super) fn sync(doc: &mut Document, host: NodeId, rows: &[Row], settled: bool) {
	render(doc, host, rows, settled);
}

fn sync_rail(doc: &mut Document, parts: Parts) {
	let view = doc.client_size(parts.scroll).h;
	let total = doc.scroll_size(parts.scroll).h;
	let offset = doc.node(parts.scroll).scroll.y;
	doc.toggle_class(parts.rail, "scrollable", total > view && view > 0.0);
	rail::set_view(doc, parts.rail, f64::from(view), f64::from(total), f64::from(offset));
}

fn clean(row: &Row) -> bool {
	row.summary
		.as_ref()
		.is_some_and(|s| s.staged == 0 && s.modified == 0 && s.untracked == 0 && s.conflicted == 0)
}

fn render(doc: &mut Document, host: NodeId, rows: &[Row], settled: bool) -> Parts {
	let has_clean = rows.iter().any(clean);
	// Let a focused row that just became clean move into view, without moving
	// the keyboard focus or unfolding for an unrelated repository update.
	let open = has_clean
		&& (doc
			.state::<Parts>(host)
			.is_some_and(|p| doc.has_class(p.fold, "open"))
			|| (doc
				.focused()
				.is_some_and(|id| doc.has_class(id, "ft-repos-row"))
				&& doc
					.state::<FocusedRow>(host)
					.is_some_and(|focused| rows.iter().any(|row| row.path == focused.0 && clean(row)))));
	let mut parts = Parts::default();
	let refresh = tr!("files_carly.repository_list.refresh");
	ui!(retain doc, host =>
		<div class="ft-repos">
			<div class="ft-repos-tools" hidden={!settled && rows.is_empty()}>
				<button class="ft-repos-refresh" class:busy={!settled && !rows.is_empty()} type="button"
					aria-label={refresh.clone()} title={refresh}
					on:click={|doc, ev: &mut Event| {
						ev.stop();
						crate::view::defer(doc, |app| super::refresh_repositories(app));
					}}><i:refresh/></button>
			</div>
			<div class="ft-repos-body">
				<div class="ft-repos-scroll" ref={&mut parts.scroll} aria-busy={flag(!settled)}>
					<div class="ft-repos-content" ref={&mut parts.content}>
						if rows.is_empty() {
							<div class="ft-repos-state" class:pending={!settled} role="status">
								{if settled { tr!("files_carly.repository_list.empty") } else { tr!("files_carly.repository_list.scanning") }}
							</div>
						}
						for lane in [false, true], key = lane {
							<div class="ft-repos-lane">
								if lane {
									<button class="ft-repos-fold" type="button" hidden={!has_clean} ref={&mut parts.fold}
										on:click={|doc: &mut Document, ev: &mut Event| {
											ev.stop();
											let open = !doc.has_class(ev.current, "open");
											set_fold(doc, ev.current, open);
										}}><i:chev-r/>{tr!("git.changes_files.no_changes")}</button>
								}
								<div class="ft-repos-rows">
									for row in rows.iter().filter(|row| clean(row) == lane), key = row.path.clone() {
										<button key-scope=repositories class="ft-repos-row" class:unreadable={row.summary.is_none()} type="button"
											on:focus={RowAction::Focus(row.path.clone())}
											on:click={RowAction::Open(row.path.clone())}>
											<span class="ft-repos-main">
												<span class="ft-repos-path"
													on:pointerenter={|doc: &mut Document, ev: &mut Event| show_truncated(doc, ev)}
													on:pointerleave={|doc: &mut Document, ev: &mut Event| clear_truncated(doc, ev)}>
													<span class="dim">{parents(&row.path)}</span>
													<span>{leaf(&row.path)}</span>
												</span>
												<span class="ft-repos-meta">
													if let Some(summary) = &row.summary {
														<span class="ft-repos-branch"
															on:pointerenter={|doc: &mut Document, ev: &mut Event| show_truncated(doc, ev)}
															on:pointerleave={|doc: &mut Document, ev: &mut Event| clear_truncated(doc, ev)}>{branch(summary)}</span>
														if summary.ahead != 0 || summary.behind != 0 {
															<span class="ft-repos-divergence">
																if summary.ahead != 0 { <span aria-label={tr!("files_carly.repository_list.ahead", count = summary.ahead)}>{format!("↑{}", summary.ahead)}</span> }
																if summary.behind != 0 { <span aria-label={tr!("files_carly.repository_list.behind", count = summary.behind)}>{format!("↓{}", summary.behind)}</span> }
															</span>
														}
													} else {
														<span class="ft-repos-error">{tr!("files_carly.repository_list.unreadable")}</span>
													}
												</span>
											</span>
											if !lane && row.summary.is_some() {
												<span class="ft-repos-stat">
													if let Some((add, del)) = row.stat {
														<span class="ft-repos-add">{format!("+{add}")}</span>
														<span class="ft-repos-del">{format!("−{del}")}</span>
													} else {
														<span class="ft-repos-stat-unavailable" aria-label={tr!("files_carly.repository_list.no_line_counts")}>"—"</span>
													}
												</span>
											}
										</button>
									}
								</div>
							</div>
						}
					</div>
				</div>
				<div class="ft-repos-rail" ref={&mut parts.rail} aria-hidden="true"/>
			</div>
		</div>
	);
	set_fold(doc, parts.fold, open);
	parts
}

fn set_fold(doc: &mut Document, fold: NodeId, open: bool) {
	doc.toggle_class(fold, "open", open);
	doc.set_attr(fold, "aria-expanded", flag(open));
}

fn show_truncated(doc: &mut Document, event: &mut Event) {
	let node = event.current;
	// Ellipsis runs are synthetic: unlike the visible path or branch runs,
	// they have no range in the underlying text.
	let truncated = doc
		.node(node)
		.layout()
		.inline
		.as_ref()
		.is_some_and(|layout| {
			layout
				.paragraph
				.lines
				.iter()
				.any(|line| line.runs.iter().any(|run| run.text_range.is_empty()))
		});
	if truncated {
		doc.set_attr(node, "title", doc.text_content(node));
	}
}

fn clear_truncated(doc: &mut Document, event: &mut Event) {
	doc.remove_attr(event.current, "title");
}

/// The checkout's folder name; a drive or file system root is its own.
fn leaf(path: &Path) -> Cow<'_, str> {
	path
		.file_name()
		.map_or_else(|| path.to_string_lossy(), OsStr::to_string_lossy)
}

/// What stands before [`leaf`], home abbreviated to `~`.
fn parents(path: &Path) -> String {
	let Some(parent) = path.parent() else {
		return String::new();
	};
	let mut parent = display_path(parent);
	if !parent.ends_with(MAIN_SEPARATOR) {
		parent.push(MAIN_SEPARATOR);
	}
	parent
}

fn branch(summary: &stencil_vcs::WorktreeSummary) -> Cow<'_, str> {
	summary
		.branch
		.as_deref()
		.map_or_else(|| tr!("git.graph.detached_head"), Cow::Borrowed)
}

fn flag(value: bool) -> &'static str {
	if value { "true" } else { "false" }
}
