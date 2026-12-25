//! Data grid: a virtualized, editable spreadsheet-style table over an app
//! model ([`GridModel`]), for result sets of any size (1M rows × 200
//! columns scroll at the cost of what is on screen).
//!
//! [`GridHandle::mount`] puts a grid in the document: its [`Grid`] state
//! (selection, the inline editor, pointer gestures, pools) lives on its root
//! node, and its handlers read the app's data through the [`GridSource`] it
//! was given, so every decision an event needs (what a key edits, whether a
//! drop is taken, what a newly mounted row shows) is made at once, in event
//! order. The app reaches the grid only through its [`GridHandle`]
//! ([`GridHandle::with`] lends grid, document and model together) and
//! receives [`GridEvent`]s as typed actions from the root
//! ([`stencil_ui::Document::on_action`]): header clicks to sort, commits,
//! context menus, drops, resizes, the rows to load. Configuration setters
//! mark the grid dirty; [`Grid::refresh`] applies them and re-reads the
//! model, [`Grid::sync`] follows scrolling and resizes cheaply.
//!
//! **Model.** Counts, header cells ([`Header`]: text, sort direction and
//! ordinal, underline/italic emphasis, title) and body cells ([`Cell`]:
//! display text the app already truncated, a [`CellKind`] class, an
//! optional [`CellStyle`] override, thumbnail and title). Rows the model
//! has not loaded answer [`Cell::loading`] (a skeleton bar);
//! [`GridEvent::Need`] tells the app which rows are mounted, so it can load
//! pages lazily and call [`Grid::refresh_rows`] when they arrive;
//! [`GridEvent::Shown`] names the cells only a horizontal change painted.
//! A source that cannot read (its data away) leaves the grid as it is; the
//! first read after it comes back asks the engine for the rows again.
//!
//! **Layout.** One scroller. A sticky header (labels, plus an optional
//! extra row of per-column app slots such as filter inputs) and, in every
//! row, a sticky leading part (row numbers and the first `N` frozen
//! columns) stay put at paint time while the rest scrolls, so nothing is
//! rewritten to follow the scroll offset. Rows are the items of an engine
//! virtual container (`div.gr-rows`, uniform `stride` px items): the
//! engine picks the rows in view and mounts or releases them through the
//! grid, each row holding a ring of cells over the shown columns in view
//! (`p mod Q`) rewritten only when what they show changes. A far jump
//! binds a band of rows per refresh ([`stencil_ui::Document::item_bind_band`]),
//! the rowgroup `aria-busy` until the view is whole. Past
//! [`stencil_ui::MAX_EXTENT`] px of rows the engine maps the scroll range
//! ([`geom::Rows`] mirrors it for hits and reveals). Under a CSS `zoom`
//! the grid's px
//! (widths, row pitch, [`GridEvent::Resized`]) stay its own: measured
//! window px (pointer, scroll offsets, the client size) are divided by the
//! zoom.
//!
//! **Keys** (grid focused; the inline editor has its own):
//!
//! | key | does |
//! |---|---|
//! | ←→↑↓ | move the current cell (⇧ extends the selection) |
//! | ⌘↑ ⌘↓ / ⌘← ⌘→ | first/last row / first/last column (⇧ extends) |
//! | Home / End, ⌘Home / ⌘End | row start/end, first/last cell |
//! | `PgUp` / `PgDn` | a page up/down (⇧ extends) |
//! | Tab / ⇧Tab | next/previous cell, wrapping rows; past the last cell: [`GridEvent::TabPastEnd`] |
//! | ⌥Tab / ⌥⇧Tab | leave the grid: the next / previous control (in its dialog) |
//! | ⏎ | edit the current cell |
//! | typing (no ⌘/⌃) | edit, replacing the value with what was typed |
//! | ⌘A | select all |
//! | ⌃Space / ⇧Space | select the current column / row |
//! | Esc | collapse the selection to the current cell |
//!
//! In the editor: ⏎ commits (⇧⏎/⌥⏎ insert a newline in a multi-line
//! value), Tab/⇧Tab commit and move, Esc cancels, leaving it commits.
//!
//! **Mouse:** click selects (⇧ extends, ⌘ toggles the cell), drag selects
//! a range (auto-scrolling past the edges), double-click edits (or, with
//! [`Grid::set_activate`], reports [`GridEvent::Activated`]); ⌘⇧-click
//! is [`GridEvent::ModClick`]; row numbers select rows (⇧/⌘ as above,
//! drag extends), the corner selects all; a header click is
//! [`GridEvent::HeaderClick`] (the app sorts or selects columns); dragging
//! a header edge resizes the column (every fully selected column with it,
//! as table browsers do), double-clicking it fits the content; a secondary
//! click anywhere is [`GridEvent::Menu`]; drops on cells the model accepts are
//! [`GridEvent::Drop`].
//!
//! **A11y:** `role=grid` (focusable, `aria-rowcount`/`aria-colcount`),
//! `row`, `gridcell` (`aria-selected`), `columnheader` (`aria-sort`),
//! `rowheader`; selection follows focus on the neutral `--row-cur` plate
//! (never an accent tint) with the current cell's ring, gray when the grid
//! is not focused.
//!
//! **Styling** (`styles/grid.css`, classes `gr-*`): the body is `--bg-3`
//! (opaque: the sticky parts cover the scrolled cells), the header `--bg-4`.

mod geom;
mod input;
mod pending;
mod select;
/// Engine-independent queryable table contracts and Grid composition.
pub mod table;
#[cfg(test)]
mod tests;
mod view;

use std::{borrow::Cow, cell::RefCell, ops::Range, rc::Rc};

use stencil_math::Vec2;
use stencil_ui::{
	Document, DragData, ImageKey, Modifiers, NodeId, RetainedComponent, Sheet, color::Rgba, sheet,
};

/// The `data-component` identity of a [`Grid`].
pub const GRID_HOST: &str = "grid";

/// The [`Grid`] component sheet (`:host`, `:host::part(...)`).
pub const GRID_SHEET: Sheet = sheet!("kit-grid.css", "../../../styles/kit-grid.css");

impl RetainedComponent for Grid {
	type Action = GridEvent;
	type Props<'a> = GridSource;
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((GRID_HOST, &GRID_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, source: GridSource) -> (NodeId, ()) {
		(GridHandle::mount(doc, parent, source).root(), ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), source: GridSource) {
		GridHandle::from_root(root).set_source(doc, source);
	}
}

use self::view::{Editor, HeadSlot, RowSlot};
pub use self::{
	geom::{Columns, MIN_WIDTH, Rows},
	select::{CellRange, GridSelection, Nav, Pos, Step, nav_for, step},
};

/// The app's sizing conventions for a grid ([`Grid::set_policy`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridPolicy {
	/// Widest a column gets from [`Grid::fit_all`] (a table's first look),
	/// in CSS px; `None` fits to the content uncapped.
	pub autofit_cap: Option<f32>,
}

/// Default row pitch in CSS px (one line of 12.5px text).
pub const ROW_HEIGHT: f32 = 26.0;

/// Header row height in CSS px.
pub const HEADER_HEIGHT: f32 = 30.0;

/// Extra header row (filters) height in CSS px.
pub const EXTRA_HEIGHT: f32 = 32.0;

/// Column width before the app sets one, in CSS px.
pub const DEFAULT_WIDTH: f32 = 120.0;

/// Px of columns kept mounted beyond each viewport edge.
const COLUMN_REACH: f32 = 160.0;

/// Rows sampled each side of the view when fitting a column.
const FIT_ROWS: usize = 500;

/// Sampled cells per column a fit lays out: the longest texts, among which
/// the widest cell all but always is (layout, not reading, is what a fit
/// costs per cell).
const FIT_CELLS: usize = 16;

/// How a body cell reads (each a CSS class on the cell).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellKind {
	/// Text, left-aligned.
	#[default]
	Plain,
	/// A number: right-aligned, tabular figures.
	Number,
	/// No value (the model's null or missing marker): italic, dim.
	Absent,
	/// Binary data: dim mono.
	Binary,
	/// A value shown through a display format: tinted.
	Formatted,
}

/// Horizontal alignment override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
	/// Start.
	Left,
	/// Center.
	Center,
	/// End.
	Right,
}

/// Per-cell look the app forces (conditional formats): wins over the
/// kind's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellStyle {
	/// Font family (`None`: the grid's).
	pub family:    Option<std::sync::Arc<str>>,
	/// Text color.
	pub fg:        Option<Rgba>,
	/// Background color.
	pub bg:        Option<Rgba>,
	/// Bold text.
	pub bold:      bool,
	/// Italic text.
	pub italic:    bool,
	/// Underlined text.
	pub underline: bool,
	/// Alignment.
	pub align:     Option<Align>,
	/// Font size in CSS px.
	pub size:      Option<f32>,
}

/// A body cell as the model shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell<'a> {
	/// Display text, already truncated by the app (newlines show as
	/// spaces unless the grid wraps).
	pub text:    Cow<'a, str>,
	/// How it reads, independent of whether the value has arrived.
	pub kind:    CellKind,
	/// Paint a skeleton instead of the value and its decorations.
	pub loading: bool,
	/// Forced look.
	pub style:   Option<CellStyle>,
	/// A small thumbnail (registered with `Document::add_image`) shown
	/// before the text.
	pub image:   Option<ImageKey>,
	/// Tooltip.
	pub title:   Option<Cow<'a, str>>,
}

impl<'a> Cell<'a> {
	/// A skeleton with the column's expected text class (plain if unknown).
	pub const fn loading(kind: CellKind) -> Self {
		Self { text: Cow::Borrowed(""), kind, loading: true, style: None, image: None, title: None }
	}

	/// A cell showing `text` as `kind`.
	pub fn new(text: impl Into<Cow<'a, str>>, kind: CellKind) -> Self {
		Self { text: text.into(), kind, loading: false, style: None, image: None, title: None }
	}

	/// With a forced look.
	#[must_use]
	pub fn style(mut self, style: CellStyle) -> Self {
		self.style = Some(style);
		self
	}

	/// With a thumbnail.
	#[must_use]
	pub const fn image(mut self, image: ImageKey) -> Self {
		self.image = Some(image);
		self
	}

	/// With a tooltip.
	#[must_use]
	pub fn title(mut self, title: impl Into<Cow<'a, str>>) -> Self {
		self.title = Some(title.into());
		self
	}
}

/// A column's sort state as its header shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sort {
	/// Descending (arrow down) rather than ascending.
	pub descending: bool,
	/// Position among several sort columns (shown as a small number);
	/// `None` for a single-column sort.
	pub ordinal:    Option<u16>,
}

/// A header cell as the model shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header<'a> {
	/// Label.
	pub text:      Cow<'a, str>,
	/// Sort indicator.
	pub sort:      Option<Sort>,
	/// Underlined label (e.g. a primary key column).
	pub underline: bool,
	/// Italic label (e.g. a foreign key column).
	pub italic:    bool,
	/// Tooltip.
	pub title:     Option<Cow<'a, str>>,
}

impl<'a> Header<'a> {
	/// A header labeled `text`.
	pub fn new(text: impl Into<Cow<'a, str>>) -> Self {
		Self { text: text.into(), ..Self::default() }
	}

	/// With a sort indicator.
	#[must_use]
	pub const fn sort(mut self, sort: Sort) -> Self {
		self.sort = Some(sort);
		self
	}

	/// Underlined (primary key).
	#[must_use]
	pub const fn underline(mut self) -> Self {
		self.underline = true;
		self
	}

	/// Italic (foreign key).
	#[must_use]
	pub const fn italic(mut self) -> Self {
		self.italic = true;
		self
	}

	/// With a tooltip.
	#[must_use]
	pub fn title(mut self, title: impl Into<Cow<'a, str>>) -> Self {
		self.title = Some(title.into());
		self
	}
}

/// How a cell edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditMode {
	/// Not at all ([`GridEvent::Denied`]).
	ReadOnly,
	/// The grid's inline editor (a single-line input, or a multi-line one
	/// for values holding newlines).
	#[default]
	Text,
	/// The app's own editor ([`GridEvent::EditRequested`]).
	Custom,
}

/// The data a grid shows, implemented by the app over its state (lent for
/// the duration of one call by the grid's [`GridSource`]).
pub trait GridModel {
	/// Row count.
	fn rows(&self) -> usize;
	/// Model column count.
	fn columns(&self) -> usize;
	/// Header cell of model column `col`.
	fn header(&self, col: usize) -> Header<'_>;
	/// Body cell (`row`, `col`); [`Cell::loading`] while not loaded.
	fn cell(&self, row: usize, col: usize) -> Cell<'_>;
	/// How cell (`row`, `col`) edits.
	fn edit_mode(&self, row: usize, col: usize) -> EditMode {
		let _ = (row, col);
		EditMode::Text
	}
	/// The full value the inline editor starts from (display text is
	/// truncated); the cell's text by default.
	fn edit_text(&self, row: usize, col: usize) -> Cow<'_, str> {
		self.cell(row, col).text
	}
	/// Whether drops onto cell (`row`, `col`) are accepted.
	fn accepts_drop(&self, row: usize, col: usize) -> bool {
		let _ = (row, col);
		false
	}
}

/// Where a mounted grid reads its data: the app's canonical rows and the
/// inputs of how they look, shared with the grid rather than copied. The
/// grid asks for the model on every event and row mount, so what it answers
/// is always current.
pub trait GridData {
	/// Lends the current model to `f` for one call and returns true; false
	/// when the data is disconnected (gone, or being changed by the app),
	/// in which case the grid does nothing and keeps what it shows.
	fn with_model(&self, f: &mut dyn FnMut(&dyn GridModel)) -> bool;
}

/// A model owned by one shared cell is its own source.
impl<M: GridModel> GridData for RefCell<M> {
	fn with_model(&self, f: &mut dyn FnMut(&dyn GridModel)) -> bool {
		let Ok(model) = self.try_borrow() else {
			return false;
		};
		f(&*model);
		true
	}
}

/// A grid's data source ([`GridData`]).
pub type GridSource = Rc<dyn GridData>;

/// What a grid's root node holds: its state and where its data comes from.
pub(super) struct GridNode {
	/// The grid.
	pub(super) grid:   Grid,
	/// Its data.
	pub(super) source: GridSource,
	/// The source refused a read since: rows the engine wanted meanwhile
	/// went unbound, so its demand is asked again once it reads.
	pub(super) stale:  bool,
}

/// Marks a row demand the engine asked for while the grid was busy (lent
/// to a handler or the app): the grid binds its rows when it is returned.
pub(super) struct DeferredRows;

/// A mounted grid: the one way the app reaches its state. A `Copy` of its
/// root; every call does nothing (or answers `None`) once the root is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridHandle {
	root: NodeId,
}

impl GridHandle {
	/// Mounts an empty grid under `parent` reading `source`. Call
	/// [`Grid::refresh`] next (through [`GridHandle::with`] or
	/// [`GridHandle::refresh`]); its events come as [`GridEvent`] actions
	/// from [`GridHandle::root`].
	pub fn mount(doc: &mut Document, parent: NodeId, source: GridSource) -> Self {
		let grid = Grid::mount(doc, parent);
		let root = grid.root;
		doc.set_state(root, GridNode { grid, source, stale: false });
		doc.attach_component::<Grid>(root, ());
		Self { root }
	}

	/// Wraps an already-mounted grid root (`div.gr`).
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// `div.gr`: give it a size (it fills its box: `position:relative`).
	/// Receive its [`GridEvent`]s here.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// The grid's state (selection, widths, the editor), when mounted and
	/// not lent out.
	pub fn get(self, doc: &Document) -> Option<&Grid> {
		doc.state::<GridNode>(self.root).map(|n| &n.grid)
	}

	/// The grid's state, mutably, for configuration that needs neither the
	/// document nor the model (widths, hidden and frozen columns, policy);
	/// [`Grid::refresh`] applies it.
	pub fn get_mut(self, doc: &mut Document) -> Option<&mut Grid> {
		doc.state_mut::<GridNode>(self.root).map(|n| &mut n.grid)
	}

	/// Reads `source` from now on (a different result set, a reopened
	/// table). Call [`Grid::refresh`] after.
	pub fn set_source(self, doc: &mut Document, source: GridSource) {
		let Some(node) = doc.state_mut::<GridNode>(self.root) else {
			return;
		};
		node.source = source;
		node.stale = false;
		let items = node.grid.items;
		// The new data's rows are asked for on the next flush.
		doc.refresh_item_demand(items);
	}

	/// Calls `f` with the grid, the document and the current model; `None`
	/// when the grid is gone or its source is disconnected. What the app
	/// calls reports nothing ([`GridEvent`]s are user input), except the
	/// rows to load ([`GridEvent::Need`]).
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Grid, &mut Document, &dyn GridModel) -> R,
	) -> Option<R> {
		let mut out = None;
		lend(doc, self.root, |grid, doc, model| out = Some(f(grid, doc, model)));
		out
	}

	/// [`GridHandle::with`] over `model`, which the app lends itself because
	/// it holds the source's data at the moment (it must answer as the
	/// source would). `None` when the grid is gone.
	pub fn with_model<R>(
		self,
		doc: &mut Document,
		model: &dyn GridModel,
		f: impl FnOnce(&mut Grid, &mut Document, &dyn GridModel) -> R,
	) -> Option<R> {
		let mut node = doc.take_state::<GridNode>(self.root)?;
		let out = f(&mut node.grid, doc, model);
		if doc.take_state::<DeferredRows>(self.root).is_some() {
			node.grid.render_rows(doc, model);
		}
		if std::mem::take(&mut node.stale) {
			// The data is back ([`lend`]).
			doc.refresh_item_demand(node.grid.items);
		}
		doc.set_state(self.root, node);
		Some(out)
	}

	/// Re-reads the model; see [`Grid::refresh`]. Whether the column count
	/// changed.
	pub fn refresh(self, doc: &mut Document) -> bool {
		self
			.with(doc, |grid, doc, model| grid.refresh(doc, model))
			.unwrap_or(false)
	}

	/// Re-reads the rows in `rows`; see [`Grid::refresh_rows`].
	pub fn refresh_rows(self, doc: &mut Document, rows: &[Range<usize>]) -> bool {
		self
			.with(doc, |grid, doc, model| grid.refresh_rows(doc, model, rows))
			.unwrap_or(false)
	}

	/// Follows scrolling and resizes; see [`Grid::sync`].
	pub fn sync(self, doc: &mut Document) {
		self.with(doc, |grid, doc, model| grid.sync(doc, model));
	}

	/// Focuses the grid (its keys work then).
	pub fn focus(self, doc: &mut Document) {
		if doc.contains(self.root) {
			doc.focus(self.root);
		}
	}
}

/// Lends grid `root`'s state, the document and its model to `f`, then
/// binds the rows the engine asked for meanwhile and gives the state back.
/// False when the grid is gone or its source disconnected (`f` did not
/// run).
pub(super) fn lend(
	doc: &mut Document,
	root: NodeId,
	f: impl FnOnce(&mut Grid, &mut Document, &dyn GridModel),
) -> bool {
	let Some(mut node) = doc.take_state::<GridNode>(root) else {
		return false;
	};
	let source = Rc::clone(&node.source);
	let mut f = Some(f);
	let ran = source.with_model(&mut |model| {
		if let Some(f) = f.take() {
			f(&mut node.grid, doc, model);
			if doc.take_state::<DeferredRows>(root).is_some() {
				node.grid.render_rows(doc, model);
			}
			if std::mem::take(&mut node.stale) {
				// Reconnected: what the engine wanted while the source was
				// away is asked again on the next flush, not left to an
				// unrelated layout.
				doc.refresh_item_demand(node.grid.items);
			}
		}
	});
	if !ran {
		node.stale = true;
	}
	doc.set_state(root, node);
	ran
}

/// What a secondary click hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuTarget {
	/// A body cell (selected first when it was not).
	Cell(Pos),
	/// Model column `col`'s header.
	Header(usize),
	/// Row `row`'s number (the row is selected first when it was not).
	RowHeader(usize),
	/// The top-left corner.
	Corner,
}

/// What a grid reports to the app: typed actions emitted from its root
/// ([`GridHandle::root`]; receive them with
/// [`stencil_ui::Document::on_action`]), delivered in event order right after
/// the handler that caused them. Methods the app calls itself report nothing
/// but [`GridEvent::Need`] and [`GridEvent::Shown`].
#[derive(Clone, Debug, PartialEq)]
pub enum GridEvent {
	/// The rows the view wants mounted (the view plus overscan), on every
	/// refresh and whenever they change: start loading only what is missing
	/// (a page that arrives calls [`Grid::refresh_rows`], which asks again).
	Need(Range<usize>),
	/// A horizontal change (a scroll, a column shown or resized) painted
	/// the cells of model columns `cols` anew in mounted rows `rows`, with
	/// no row loaded or damaged: what reading them asked of the app
	/// (conditions to decide) concerns only those cells.
	Shown {
		/// The rows painted.
		rows: Range<usize>,
		/// The model columns painted.
		cols: Range<usize>,
	},
	/// A header was clicked (not resized): sort, or select the
	/// column through [`Grid::select_columns`].
	HeaderClick {
		/// Model column.
		col:  usize,
		/// Modifiers held.
		mods: Modifiers,
	},
	/// The selection or the current cell changed.
	Selection,
	/// An inline edit was committed (⏎, Tab, leaving the editor).
	Commit {
		/// Row.
		row:  usize,
		/// Model column.
		col:  usize,
		/// The editor's text.
		text: String,
	},
	/// The inline editor opened: `input` is its `<input>`/`<textarea>`
	/// (listen to its `Input` events for completion), `slot` an empty box
	/// under it for app content (a completion list, FK values); cleared
	/// when it closes.
	EditOpened {
		/// Row.
		row:   usize,
		/// Model column.
		col:   usize,
		/// The text field.
		input: NodeId,
		/// The app's box under it.
		slot:  NodeId,
	},
	/// The inline editor closed (after its commit, or canceled).
	EditClosed {
		/// Row.
		row: usize,
		/// Model column.
		col: usize,
	},
	/// Editing was asked on an [`EditMode::Custom`] cell: open the app's
	/// editor. `initial` is the typed text when typing started it.
	EditRequested {
		/// Row.
		row:     usize,
		/// Model column.
		col:     usize,
		/// Typed text.
		initial: Option<String>,
	},
	/// Editing was asked on an [`EditMode::ReadOnly`] cell.
	Denied {
		/// Row.
		row: usize,
		/// Model column.
		col: usize,
	},
	/// Tab past the last cell (the app may add a row).
	TabPastEnd,
	/// A cell was double-clicked while [`Grid::set_activate`] is on (the
	/// app opens its own editor; ⏎ and typing still edit inline).
	Activated {
		/// Row.
		row: usize,
		/// Model column.
		col: usize,
	},
	/// A secondary click at viewport (`x`, `y`).
	Menu {
		/// What was hit.
		target: MenuTarget,
		/// Viewport x.
		x:      f32,
		/// Viewport y.
		y:      f32,
	},
	/// Data was dropped on a cell that accepts drops.
	Drop {
		/// Row.
		row:  usize,
		/// Model column.
		col:  usize,
		/// What was dropped.
		data: DragData,
	},
	/// A ⌘⇧ / ⌃⇧ click on a cell (e.g. follow a foreign key, open a URL);
	/// the selection is left alone.
	ModClick {
		/// Row.
		row:  usize,
		/// Model column.
		col:  usize,
		/// Modifiers held.
		mods: Modifiers,
	},
	/// The user resized columns (edge drag, double-click fit): (model
	/// column, width) pairs to persist.
	Resized(Vec<(usize, f32)>),
}

/// What [`Grid::edit`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditStart {
	/// The inline editor opened (see [`GridEvent::EditOpened`]).
	Opened {
		/// The text field.
		input: NodeId,
		/// The app's box under it.
		slot:  NodeId,
	},
	/// The cell is [`EditMode::Custom`]: the app edits it its way.
	Custom,
	/// The cell is read-only, or out of range.
	Denied,
}

/// An in-progress pointer gesture.
#[derive(Clone, Debug, PartialEq)]
enum Drag {
	/// Selecting cells.
	Cells,
	/// Selecting rows from the row numbers.
	Rows,
	/// Resizing `cols` (model columns) from `x0` where `col` was `w0` wide.
	Resize {
		/// The dragged column.
		col:  usize,
		/// Every column resized with it.
		cols: Vec<usize>,
		/// Pointer x at the press.
		x0:   f32,
		/// The dragged column's width at the press.
		w0:   f32,
	},
}

/// A data grid's state, DOM and pools. Owned by its root node and reached
/// through its [`GridHandle`]; see the module docs.
pub struct Grid {
	/// `div.gr` (focusable, `role=grid`).
	root:        NodeId,
	/// The scroll container.
	scroller:    NodeId,
	/// The content box (header + rows): the containing block of the
	/// editor.
	body:        NodeId,
	/// The sticky header.
	head:        NodeId,
	/// Its sticky leading part (corner, frozen headers, frozen slots).
	head_fz:     NodeId,
	/// Row of the corner and frozen header cells.
	head_top:    NodeId,
	/// The corner.
	corner:      NodeId,
	/// Row of the frozen extra slots.
	extra_fz:    NodeId,
	/// The extra row's spacer under the corner.
	extra_gap:   NodeId,
	/// Scrolled header cells' layer.
	head_row:    NodeId,
	/// Scrolled extra slots' layer.
	extra_row:   NodeId,
	/// The rows' virtual container (`div.gr-rows`).
	items:       NodeId,
	/// The inline editor's elements.
	editor:      Editor,
	/// Row pitch.
	stride:      f32,
	/// Wrap (multi-line rows).
	wrap:        bool,
	/// Row numbers shown.
	numbers:     bool,
	/// Frozen leading model columns.
	frozen:      usize,
	/// Width per model column.
	widths:      Vec<f32>,
	/// Hidden per model column.
	hidden:      Vec<bool>,
	/// The extra header row is shown.
	extra:       bool,
	/// Extra-row slots per model column.
	slots:       Vec<NodeId>,
	/// Row count as last read.
	rows:        usize,
	/// Model column count as last read.
	cols:        usize,
	/// Horizontal layout.
	columns:     Columns,
	/// Layout must be rebuilt.
	dirty:       bool,
	/// The mounted rows (the engine's window), in mount order.
	live:        Vec<RowSlot>,
	/// Scrolled header cells' ring.
	heads:       Vec<HeadSlot>,
	/// Frozen header cells.
	frozen_head: Vec<HeadSlot>,
	/// Cell ring size per row.
	q:           usize,
	/// Rows in view.
	visible:     Range<usize>,
	/// Mounted scrolled positions.
	colwin:      Range<usize>,
	/// Rows last passed to [`GridModel::need`].
	needed:      Range<usize>,
	/// Requested rows not yet bound (including lookahead). A busy rowgroup
	/// exposes its real rows, never a placeholder cell or obsolete value.
	pending:     usize,
	/// A large arrival is replacing still-empty row placeholders over refreshes.
	publishing:  bool,
	/// The refresh ([`stencil_ui::Document::refresh_stamp`]) that published the
	/// last band.
	published:   Option<u64>,
	/// Selection.
	sel:         GridSelection,
	/// Pointer gesture.
	drag:        Option<Drag>,
	/// Last pointer position during a drag (viewport px).
	pointer:     Vec2,
	/// An auto-scroll tick is scheduled.
	ticking:     bool,
	/// A resize just ended: the click it makes is not a header click.
	resized:     bool,
	/// Cell a drag hovers.
	drop:        Option<Pos>,
	/// Events for the app, emitted when the handler that queued them ends.
	outbox:      Vec<GridEvent>,
	/// Double-click reports [`GridEvent::Activated`] instead of editing.
	activate:    bool,
	/// The app's sizing conventions.
	policy:      GridPolicy,
}

impl Grid {
	/// `div.gr`: give it a size (it fills its box: `position:relative`).
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// The scroll container.
	pub const fn scroller(&self) -> NodeId {
		self.scroller
	}

	/// Focuses the grid (its keys work then).
	pub fn focus(&self, doc: &mut Document) {
		doc.focus(self.root);
	}

	/// Row pitch in CSS px.
	pub const fn row_height(&self) -> f32 {
		self.stride
	}

	/// Sets the row pitch ("adjust rows to contents" is a taller
	/// pitch with [`Grid::set_wrap`]). Applied by [`Grid::refresh`].
	pub fn set_row_height(&mut self, px: f32) {
		let px = px.max(12.0);
		if px != self.stride {
			self.stride = px;
			self.dirty = true;
		}
	}

	/// Wraps cell text onto several lines, top-aligned (for taller rows).
	pub fn set_wrap(&mut self, doc: &mut Document, wrap: bool) {
		self.wrap = wrap;
		doc.toggle_class(self.root, "wrap", wrap);
	}

	/// Makes a double-click on a cell report [`GridEvent::Activated`]
	/// rather than open the inline editor (e.g. to open an Edit Cell panel).
	pub const fn set_activate(&mut self, on: bool) {
		self.activate = on;
	}

	/// The app's sizing conventions.
	pub const fn policy(&self) -> GridPolicy {
		self.policy
	}

	/// Sets the app's sizing conventions (used by the next fit).
	pub const fn set_policy(&mut self, policy: GridPolicy) {
		self.policy = policy;
	}

	/// Shows or hides the row numbers. Applied by [`Grid::refresh`].
	pub const fn set_row_numbers(&mut self, shown: bool) {
		if shown != self.numbers {
			self.numbers = shown;
			self.dirty = true;
		}
	}

	/// Frozen leading model columns.
	pub const fn frozen(&self) -> usize {
		self.frozen
	}

	/// Freezes the first `n` model columns (0 unfreezes). Applied by
	/// [`Grid::refresh`].
	pub const fn set_frozen(&mut self, n: usize) {
		if n != self.frozen {
			self.frozen = n;
			self.dirty = true;
		}
	}

	/// Whether model column `col` is hidden.
	pub fn is_hidden(&self, col: usize) -> bool {
		self.hidden.get(col).copied().unwrap_or(false)
	}

	/// Hides exactly `cols` (model columns). Applied by [`Grid::refresh`].
	pub fn set_hidden(&mut self, cols: &[usize]) {
		let mut hidden = vec![false; self.cols.max(cols.iter().max().map_or_default(|m| m + 1))];
		for &c in cols {
			hidden[c] = true;
		}
		if hidden != self.hidden {
			self.hidden = hidden;
			self.dirty = true;
		}
	}

	/// Width of model column `col` in CSS px.
	pub fn width(&self, col: usize) -> f32 {
		self.widths.get(col).copied().unwrap_or(DEFAULT_WIDTH)
	}

	/// Every model column's width.
	pub fn widths(&self) -> &[f32] {
		&self.widths
	}

	/// Sets model column widths from the first (missing ones keep theirs,
	/// or the default). Applied by [`Grid::refresh`].
	pub fn set_widths(&mut self, widths: &[f32]) {
		for (col, &w) in widths.iter().enumerate() {
			self.set_width(col, w);
		}
	}

	/// Sets model column `col`'s width. Applied by [`Grid::refresh`].
	pub fn set_width(&mut self, col: usize, width: f32) {
		if self.widths.len() <= col {
			self.widths.resize(col + 1, DEFAULT_WIDTH);
		}
		let width = width.max(MIN_WIDTH);
		if self.widths[col] != width {
			self.widths[col] = width;
			self.dirty = true;
		}
	}

	/// Shows or hides the extra header row of per-column app slots (filter
	/// inputs). Applied by [`Grid::refresh`].
	pub const fn set_extra_row(&mut self, shown: bool) {
		if shown != self.extra {
			self.extra = shown;
			self.dirty = true;
		}
	}

	/// Model column `col`'s extra-row slot (an empty box the app fills; it
	/// lives as long as the column count does not shrink past it). Exists
	/// after a [`Grid::refresh`] with the extra row on.
	pub fn extra_slot(&self, col: usize) -> Option<NodeId> {
		self.slots.get(col).copied()
	}

	/// The model's counts as last read: (rows, columns).
	pub const fn shape(&self) -> (usize, usize) {
		(self.rows, self.cols)
	}

	/// The horizontal layout (shown columns, frozen count, edges).
	pub const fn columns(&self) -> &Columns {
		&self.columns
	}

	/// Rows in view as of the last sync.
	pub fn visible_rows(&self) -> Range<usize> {
		self.visible.clone()
	}

	/// The row demand (including overscan) and model columns currently painted.
	pub fn demand(&self) -> (Range<usize>, impl DoubleEndedIterator<Item = usize> + '_) {
		let columns = &self.columns.shown;
		let frozen = columns.get(..self.columns.frozen).unwrap_or_default();
		let scrolled = columns.get(self.colwin.clone()).unwrap_or_default();
		(self.needed.clone(), frozen.iter().chain(scrolled).copied())
	}

	/// The selection.
	pub const fn selection(&self) -> &GridSelection {
		&self.sel
	}

	/// The current cell.
	pub const fn current(&self) -> Option<Pos> {
		self.sel.cursor()
	}

	/// The cell being edited inline.
	pub const fn editing(&self) -> Option<Pos> {
		self.editor.pos
	}
}
