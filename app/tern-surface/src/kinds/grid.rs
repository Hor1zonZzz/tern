//! A Surface data grid: program-owned pages, native scrolling, and header
//! actions.

use std::{cell::RefCell, ops::Range, rc::Rc};

use serde_json::{Value, json};
use stencil_hash::HashMap;
use stencil_kit::grid::{
	Cell, CellKind, EditMode, GridEvent, GridHandle, GridModel, GridSelection, Header, Sort,
};
use stencil_term::{Document, Kind, Node, surface::EpochId};
use stencil_ui::{Document as Ui, ScrollBehavior};

use crate::{
	props::Props,
	view::{Cx, FitWhen, Mounted, State, queue_act},
};

const PAGE_ROWS: usize = 16;
const PAGE_COLS: usize = 8;

struct Column {
	id:    String,
	label: String,
	sort:  Option<Sort>,
}

struct Page {
	id:    Box<str>,
	epoch: EpochId,
	seen:  EpochId,
	width: usize,
	cells: Vec<Cell<'static>>,
}

fn cell(value: &Value) -> Option<Cell<'static>> {
	Some(match value {
		Value::String(text) => Cell::new(text.clone(), CellKind::Plain),
		Value::Number(n) => Cell::new(n.to_string(), CellKind::Number),
		Value::Bool(b) => Cell::new(if *b { "true" } else { "false" }, CellKind::Plain),
		Value::Null => Cell::new("NULL", CellKind::Absent),
		_ => return None,
	})
}

fn index(value: Option<&Value>) -> Option<usize> {
	usize::try_from(value?.as_u64()?).ok()
}

fn start(index: usize, size: usize) -> usize {
	index / size * size
}

fn page_span(wanted: Range<usize>, size: usize, limit: usize) -> Range<usize> {
	start(wanted.start, size)..wanted.end.div_ceil(size).saturating_mul(size).min(limit)
}

#[derive(Default)]
struct Model {
	props_at: Option<EpochId>,
	revision: String,
	rows:     usize,
	cols:     Vec<Column>,
	sort:     Option<String>,
	pages:    HashMap<(usize, usize), Page>,
	asked:    Option<(Range<usize>, Range<usize>)>,
}

impl Model {
	fn props(&mut self, node: &Node) -> bool {
		let p = Props(node.props());
		let revision = p.str("revision").unwrap_or_default();
		let reset = self.revision != revision;
		if reset {
			revision.clone_into(&mut self.revision);
			self.pages.clear();
			self.asked = None;
		}
		self.rows = index(p.get("rows")).unwrap_or_default().min(usize::MAX - 2);
		self.cols = p
			.arr("cols")
			.iter()
			.enumerate()
			.map(|(i, value)| {
				let column = value.as_object().map(Props);
				Column {
					id:    column
						.and_then(|p| p.str("id"))
						.map_or_else(|| i.to_string(), str::to_owned),
					label: column
						.and_then(|p| p.str("label"))
						.unwrap_or_default()
						.to_owned(),
					sort:  match column.and_then(|p| p.str("sort")) {
						Some("asc") => Some(Sort { descending: false, ordinal: None }),
						Some("desc") => Some(Sort { descending: true, ordinal: None }),
						_ => None,
					},
				}
			})
			.collect();
		self.sort = p
			.obj("actions")
			.and_then(|a| a.str("sort"))
			.map(str::to_owned);
		reset
	}

	fn update_pages(&mut self, doc: &Document, node: &Node) -> Vec<Range<usize>> {
		let seen = doc.subtree_epoch(node);
		let mut changed = Vec::new();
		for child in doc
			.children(node)
			.filter(|child| child.kind() == Kind::GridPage)
		{
			let p = Props(child.props());
			if p.str("revision").unwrap_or_default() != self.revision {
				continue;
			}
			let (Some(row), Some(col)) = (index(p.get("row")), index(p.get("col"))) else {
				continue;
			};
			if row >= self.rows
				|| col >= self.cols.len()
				|| !row.is_multiple_of(PAGE_ROWS)
				|| !col.is_multiple_of(PAGE_COLS)
			{
				continue;
			}
			let height = PAGE_ROWS.min(self.rows - row);
			let width = PAGE_COLS.min(self.cols.len() - col);
			let epoch = doc.node_epoch(child);
			if let Some(page) = self.pages.get_mut(&(row, col)) {
				if page.seen == seen {
					continue;
				}
				if page.epoch == epoch
					&& *page.id == *child.id()
					&& page.width == width
					&& page.cells.len() == height * width
				{
					page.seen = seen;
					continue;
				}
			}
			let data = p.arr("cells");
			if data.len() != height
				|| !data
					.iter()
					.all(|r| r.as_array().is_some_and(|r| r.len() == width))
			{
				continue;
			}
			let Some(cells) = data
				.iter()
				.filter_map(Value::as_array)
				.flatten()
				.map(cell)
				.collect::<Option<Vec<_>>>()
			else {
				continue;
			};
			self
				.pages
				.insert((row, col), Page { id: child.id().into(), epoch, seen, width, cells });
			changed.push(row..row + height);
		}
		changed.extend(
			self
				.pages
				.extract_if(|_, page| page.seen != seen)
				.map(|((row, _), _)| row..row.saturating_add(PAGE_ROWS)),
		);
		changed.sort_unstable_by_key(|r| (r.start, r.end));
		changed.dedup();
		changed
	}
}

impl GridModel for Model {
	fn rows(&self) -> usize {
		self.rows
	}

	fn columns(&self) -> usize {
		self.cols.len()
	}

	fn header(&self, col: usize) -> Header<'_> {
		let Some(column) = self.cols.get(col) else {
			return Header::default();
		};
		Header { sort: column.sort, ..Header::new(&column.label) }
	}

	fn cell(&self, row: usize, col: usize) -> Cell<'_> {
		let Some(page) = self
			.pages
			.get(&(start(row, PAGE_ROWS), start(col, PAGE_COLS)))
		else {
			return Cell::loading(CellKind::Plain);
		};
		let cell = &page.cells[row % PAGE_ROWS * page.width + col % PAGE_COLS];
		Cell::new(cell.text.as_ref(), cell.kind)
	}

	fn edit_mode(&self, _: usize, _: usize) -> EditMode {
		EditMode::ReadOnly
	}
}

struct MountedGrid {
	handle: GridHandle,
	model:  Rc<RefCell<Model>>,
}

impl MountedGrid {
	fn mount(cx: &mut Cx<'_>, node: &Node, parent: stencil_ui::NodeId) -> Self {
		let model = Rc::new(RefCell::new(Model::default()));
		let handle = GridHandle::mount(cx.ui, parent, model.clone());
		let id = node.id().to_owned();
		let shared = Rc::clone(&model);
		let state = Rc::downgrade(cx.rc);
		cx.ui
			.on_action::<GridEvent>(handle.root(), move |ui, event| {
				let Some(state) = state.upgrade() else {
					return false;
				};
				let Ok(mut st) = state.try_borrow_mut() else {
					return false;
				};
				match event {
					GridEvent::Need(_) | GridEvent::Shown { .. } => {
						request(&mut st, ui, handle, &mut shared.borrow_mut(), &id);
					},
					&GridEvent::HeaderClick { col, mods } => {
						let model = shared.borrow();
						if let (Some(column), Some(action)) = (model.cols.get(col), &model.sort) {
							queue_act(&mut st, &id, Some(&column.id), action, mods);
						}
					},
					_ => return false,
				}
				true
			});
		Self { handle, model }
	}
}

fn request(st: &mut State, ui: &Ui, handle: GridHandle, model: &mut Model, id: &str) {
	let Some(grid) = handle.get(ui) else { return };
	let (rows, mut cols) = grid.demand();
	let Some(first) = cols.next() else {
		model.asked = None;
		return;
	};
	if rows.is_empty() || rows.start >= model.rows {
		model.asked = None;
		return;
	}
	let last = cols.next_back().unwrap_or(first);
	let rows = page_span(rows, PAGE_ROWS, model.rows);
	let cols = page_span(first..last + 1, PAGE_COLS, model.cols.len());
	let demand = (rows, cols);
	if model.asked.as_ref() == Some(&demand) {
		return;
	}
	let (rows, cols) = &demand;
	st.event(json!({"ev": "range", "id": id, "revision": model.revision,
		"from": rows.start, "to": rows.end, "colFrom": cols.start, "colTo": cols.end}));
	model.asked = Some(demand);
}

/// Attaches the kit grid and updates its model from the grid's data children.
pub(super) fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let el = m.el;
	m.fit = Some(FitWhen { box_size: true, scroll: true, ..FitWhen::default() });
	let mounted = m
		.state::<Option<MountedGrid>>()
		.get_or_insert_with(|| MountedGrid::mount(cx, node, el));
	let doc = cx.doc();
	let mut model = mounted.model.borrow_mut();
	let at = Some(doc.node_epoch(node));
	let props = model.props_at != at;
	let reset = props && model.props(node);
	model.props_at = at;
	let changed = model.update_pages(doc, node);
	drop(model);
	let handle = mounted.handle;
	if props {
		handle.with(cx.ui, |grid, ui, model| {
			if reset {
				let scroller = grid.scroller();
				ui.scroll_to(scroller, ui.node(scroller).scroll.x, 0.0, ScrollBehavior::Instant);
				grid.set_selection(ui, GridSelection::new());
			}
			grid.refresh(ui, model);
		});
	} else if !changed.is_empty() {
		handle.refresh_rows(cx.ui, &changed);
	}
}

/// Resizes the native viewport and reports its current page window.
pub(super) fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let Some(mounted) = m.state::<Option<MountedGrid>>() else {
		return;
	};
	mounted.handle.sync(cx.ui);
	request(cx.st, cx.ui, mounted.handle, &mut mounted.model.borrow_mut(), node.id());
}
