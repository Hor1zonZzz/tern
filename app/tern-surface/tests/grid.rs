//! A program supplies pages only after the native grid asks for them.

use serde_json::{Value, json};
use stencil_ui::{NodeId, ScrollBehavior};

use crate::support::Pane;

fn columns(count: usize) -> Vec<Value> {
	(0..count)
		.map(|i| json!({"id": format!("c{i}"), "label": format!("Column {i}")}))
		.collect()
}

fn grid(rows: u64, cols: usize) -> Pane {
	let mut pane = Pane::new();
	pane.clip(600.0);
	pane.main(&[json!({"id":"data", "k":"grid", "p":{
		"rows":rows, "cols":columns(cols), "revision":"original", "actions":{"sort":"order"}
	}})]);
	pane
}

#[track_caller]
fn range(pane: &mut Pane) -> Value {
	let events = pane.events();
	events
		.iter()
		.rfind(|event| event["ev"] == "range" && event["id"] == "data")
		.unwrap_or_else(|| panic!("expected a grid range, got {events:?}"))
		.clone()
}

fn page(id: &str, revision: &str, row: u64, col: u64, cells: Value) -> Value {
	json!(["add", id, "data", null, {"id":id, "k":"grid-page", "p":{
		"revision":revision, "row":row, "col":col, "cells":cells
	}}])
}

fn element(pane: &Pane, selector: &str) -> NodeId {
	pane
		.app
		.ui
		.query_all(selector)
		.expect("valid selector")
		.into_iter()
		.find(|&el| pane.app.ui.is_attached(el))
		.unwrap_or_else(|| panic!("no {selector}"))
}

fn text(pane: &Pane) -> String {
	pane
		.app
		.ui
		.text_content(pane.el("data").expect("mounted grid"))
}

#[test]
fn grid_requests_both_axes_and_fills_an_async_page_at_the_end() {
	const ROWS: u64 = 1_000_003;
	let mut pane = grid(ROWS, 19);
	let first = range(&mut pane);
	assert_eq!(first["from"], 0);
	assert_eq!(first["colFrom"], 0);
	assert!(first["to"].as_u64().unwrap() < 200, "{first}");
	assert!(first["colTo"].as_u64().unwrap() < 19, "{first}");
	assert!(pane.app.ui.query_all(".gr-c").unwrap().len() < 2000);

	let scroller = element(&pane, ".gr-scroll");
	pane
		.app
		.ui
		.scroll_to(scroller, 10_000.0, 0.0, ScrollBehavior::Instant);
	pane.pass(16.0);
	assert!(pane.app.ui.node(scroller).scroll.x > 0.0, "wide grid scrolls");
	let right = range(&mut pane);
	assert_eq!(right["from"], 0);
	assert!(right["colFrom"].as_u64().unwrap() >= 8);
	assert_eq!(right["colTo"], 19);

	let x = pane.app.ui.node(scroller).scroll.x;
	pane
		.app
		.ui
		.scroll_to(scroller, x, 1.0e9, ScrollBehavior::Instant);
	pane.pass(16.0);
	assert!(pane.app.ui.node(scroller).scroll.y > 0.0, "long grid scrolls");
	let bottom = range(&mut pane);
	assert!(bottom["from"].as_u64().unwrap() > ROWS - 200);
	assert_eq!(bottom["to"], ROWS);
	assert_eq!(bottom["colTo"], 19);
	let tail = page(
		"tail",
		"original",
		ROWS / 16 * 16,
		16,
		json!([[16, 17, 18], [26, 27, 28], [36, 37, "last loaded cell"]]),
	);
	pane.frame(json!([tail]));
	pane.pass(16.0);
	assert!(text(&pane).contains("last loaded cell"));
	assert_eq!(pane.events().iter().filter(|e| e["ev"] == "range").count(), 0);

	pane.frame(json!([["del", "tail"]]));
	pane.sync();
	assert!(!text(&pane).contains("last loaded cell"));
	pane
		.app
		.ui
		.scroll_to(scroller, x, 0.0, ScrollBehavior::Instant);
	pane.pass(16.0);
	assert_eq!(range(&mut pane)["from"], 0);
	pane
		.app
		.ui
		.scroll_to(scroller, x, 1.0e9, ScrollBehavior::Instant);
	pane.pass(16.0);
	assert_eq!(range(&mut pane)["to"], ROWS);

	pane.frame(json!([["set", "data", {"rows":ROWS + 1}]]));
	pane.pass(16.0);
	let extended = range(&mut pane);
	assert_eq!(extended["revision"], "original");
	assert_eq!(extended["to"], ROWS + 1);
	let grown = page(
		"tail",
		"original",
		ROWS / 16 * 16,
		16,
		json!([[16, 17, 18], [26, 27, 28], [36, 37, 38], [46, 47, "appended cell"]]),
	);
	pane.frame(json!([grown]));
	pane.pass(16.0);
	pane
		.app
		.ui
		.scroll_to(scroller, x, 1.0e9, ScrollBehavior::Instant);
	pane.pass(16.0);
	assert!(text(&pane).contains("appended cell"));
}

#[test]
fn grid_reports_a_header_action_and_keeps_only_the_filtered_revision() {
	let mut pane = grid(3, 2);
	assert_eq!(range(&mut pane)["to"], 3);
	pane.frame(json!([page(
		"first",
		"original",
		0,
		0,
		json!([["unfiltered value", 1], ["other value", 2], ["tail", 3]])
	)]));
	pane.sync();
	assert!(text(&pane).contains("unfiltered value"));
	let header = element(&pane, ".gr-h[aria-colindex='1']");
	pane.click(header);
	pane.sync();
	assert!(
		pane
			.events()
			.contains(&json!({"ev":"action", "sf":"s1", "id":"data", "act":"order", "item":"c0"}))
	);
	assert!(text(&pane).contains("unfiltered value"));

	pane.frame(json!([["set", "data", {"rows":1, "revision":"filtered", "cols":[
		{"id":"c0","label":"Column 0","sort":"desc"}, {"id":"c1","label":"Column 1"}
	]}]]));
	pane.sync();
	let filtered = range(&mut pane);
	assert_eq!(filtered["revision"], "filtered");
	assert_eq!(filtered["to"], 1);
	assert!(!text(&pane).contains("unfiltered value"));

	pane.frame(json!([page("late", "original", 0, 0, json!([["stale value", 4]]))]));
	pane.sync();
	assert!(!text(&pane).contains("stale value"));
	pane.frame(json!([page("new", "filtered", 0, 0, json!([["filtered value", null]]))]));
	pane.sync();
	assert!(text(&pane).contains("filtered value"));

	pane.frame(json!([["set", "data", {"rows":0, "revision":"empty"}]]));
	pane.sync();
	assert!(!text(&pane).contains("filtered value"));
	assert!(pane.events().iter().all(|e| e["ev"] != "range"));
}
