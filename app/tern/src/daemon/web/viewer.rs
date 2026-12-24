//! What a viewer token's connection may see and say on `/wire`: one
//! session's terminals, live, and nothing else.
//!
//! The daemon takes the connection for a window showing every window
//! ([`Request::Hello`]'s `every`): it is no window of any key, so it keeps no
//! sessions running, holds no sizes and closes nothing. [`Viewer`] stands
//! between it and the browser and lets through only what it lists, in both
//! directions; a message it does not list, or that this build does not know,
//! is dropped, so what a later protocol adds stays closed until listed here.
//!
//! - Structures reach the browser cut down to the session
//!   ([`Structure::watched`]), and only when that part changed.
//! - A pane's messages reach it only while the session holds the pane, from a
//!   whole screen on. Output of other panes is dropped here and its credit
//!   returned, or it would use up the viewer's.
//! - Requests to read a pane of the session go to the daemon. Everything else
//!   (input, sizes, structures, files, plugins, …) does not; an edit of the
//!   structure is answered with the structure as it is, which undoes it in the
//!   browser.

use std::{io, sync::Arc};

use bytes::Bytes;
use stencil_hash::HashSet;
use tokio::{
	io::{AsyncWrite, BufReader},
	net::tcp::OwnedReadHalf,
	sync::Mutex,
};

use super::{compute, ws};
use crate::{
	daemon::{
		transport::{self, Stream},
		wire::{self, ClientKind, DecodeError, Reply, Request},
	},
	session::attach::Structure,
};

/// The protocol level a viewer's page and daemon need: below it the daemon
/// pushes every screen unasked and wakes sleeping panes for the page.
const LEVEL: u32 = wire::HIBERNATE_LEVEL;

/// What one message leads to: replies for the browser and requests for the
/// daemon, in order.
#[derive(Debug, Default)]
struct Step {
	/// Frame payloads for the browser.
	down: Vec<Bytes>,
	/// Requests for the daemon.
	up:   Vec<Request>,
}

impl Step {
	/// Only `reply`, for the browser.
	fn tell(reply: &Reply) -> Self {
		Self { down: vec![reply.encode().into()], up: Vec::new() }
	}

	/// Only `request`, for the daemon.
	fn ask(request: Request) -> Self {
		Self { down: Vec::new(), up: vec![request] }
	}
}

/// One viewer's connection, as far as what it may see goes.
struct Viewer {
	/// The website data key of the session it watches
	/// (`crate::session::attach::SavedSpace::key`).
	session: String,
	/// It said hello.
	greeted: bool,
	/// The session's structure as the browser last got it (JSON).
	layout:  String,
	/// The daemon's run, once it listed its panes.
	epoch:   Option<u64>,
	/// The session's panes.
	panes:   HashSet<u64>,
	/// Every pane the daemon said it runs.
	running: HashSet<u64>,
	/// The session's panes whose messages go through: the browser has their
	/// screen, or gets it first.
	live:    HashSet<u64>,
}

impl Viewer {
	/// A viewer of session `session` that has not said hello.
	fn new(session: String) -> Self {
		Self {
			session,
			greeted: false,
			layout: String::new(),
			epoch: None,
			panes: HashSet::default(),
			running: HashSet::default(),
			live: HashSet::default(),
		}
	}

	/// Takes the session's part of structure `layout`; whether it changed.
	///
	/// # Errors
	/// When the session is not in it (any more).
	fn take(&mut self, layout: Option<&str>) -> io::Result<bool> {
		let part = layout
			.and_then(|json| serde_json::from_str::<Structure>(json).ok())
			.and_then(|all| all.watched(&self.session))
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the session is not running"))?;
		let json = serde_json::to_string(&part)?;
		if json == self.layout {
			return Ok(false);
		}
		self.layout = json;
		self.panes = part.panes.iter().map(|pane| pane.id).collect();
		self.live.retain(|pane| self.panes.contains(pane));
		Ok(true)
	}

	/// The session's structure for the browser. Its revision is left out: it
	/// counts the other sessions' changes too.
	fn structure(&self) -> Reply {
		Reply::Layout { json: self.layout.clone(), revision: 0 }
	}

	/// The session's panes that run in `epoch`, for the browser to sync.
	fn listing(&self, epoch: u64) -> Reply {
		let mut panes: Vec<u64> = self.panes.intersection(&self.running).copied().collect();
		panes.sort_unstable();
		Reply::Panes { epoch, panes }
	}

	/// What the daemon's message `payload` leads to.
	///
	/// # Errors
	/// When the session ended or the daemon is too old, or broken.
	fn reply(&mut self, payload: Bytes) -> io::Result<Step> {
		let reply = match Reply::decode(payload.clone()) {
			Ok(reply) => reply,
			Err(DecodeError::Unknown) => return Ok(Step::default()),
			Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
		};
		let pane = match reply {
			Reply::Welcome { ids, layout, identity, conn, version, .. } => {
				if version < LEVEL {
					return Err(io::Error::other(
						"the session daemon is older than this server; restart it to share sessions",
					));
				}
				self.take(layout.as_deref())?;
				return Ok(Step::tell(&Reply::Welcome {
					ids,
					layout: Some(self.layout.clone()),
					panes: 0,
					identity,
					conn,
					build: None,
					version,
					plugins: None,
					window: Some(String::new()),
					room: None,
				}));
			},
			Reply::Panes { epoch, panes } => {
				self.running = panes.into_iter().collect();
				// Nothing of a pane comes before the browser syncs it.
				if self.epoch.replace(epoch).is_none() {
					self.live = self.panes.intersection(&self.running).copied().collect();
				}
				return Ok(Step::tell(&self.listing(epoch)));
			},
			Reply::Layout { json, .. } => {
				if !self.take(Some(&json))? {
					return Ok(Step::default());
				}
				let mut step = Step::tell(&self.structure());
				// Panes that ran before the session held them: their screens
				// were dropped, so the browser asks for them.
				if let Some(epoch) = self.epoch
					&& self
						.panes
						.iter()
						.any(|pane| self.running.contains(pane) && !self.live.contains(pane))
				{
					step.down.push(self.listing(epoch).encode().into());
				}
				return Ok(step);
			},
			Reply::Quit => return Ok(Step { down: vec![payload], up: Vec::new() }),
			Reply::Synced { pane, gone: true, .. } => {
				self.running.remove(&pane);
				self.live.remove(&pane);
				return Ok(if self.panes.contains(&pane) {
					Step { down: vec![payload], up: Vec::new() }
				} else {
					Step::default()
				});
			},
			Reply::Synced { pane, seq, lines, replayed, gone, generation, child_pid: Some(_) } => {
				self.running.insert(pane);
				return Ok(if self.live.contains(&pane) {
					// Its process id is the host's business.
					Step::tell(&Reply::Synced {
						pane,
						seq,
						lines,
						replayed,
						gone,
						generation,
						child_pid: None,
					})
				} else {
					Step::default()
				});
			},
			// A whole screen: whatever follows it applies.
			Reply::Snapshot { pane, .. }
			| Reply::CheckpointPart { pane, .. }
			| Reply::Hibernated { pane, .. } => {
				self.running.insert(pane);
				if self.panes.contains(&pane) {
					self.live.insert(pane);
				}
				pane
			},
			Reply::Output { pane, credit, .. } | Reply::PaneReceipt { pane, bytes: credit }
				if !self.live.contains(&pane) =>
			{
				return Ok(if credit == 0 {
					Step::default()
				} else {
					Step::ask(Request::PaneCredit { pane, bytes: credit })
				});
			},
			Reply::Output { pane, .. }
			| Reply::PaneReceipt { pane, .. }
			| Reply::Synced { pane, .. }
			| Reply::History { pane, .. }
			| Reply::Blob { pane, .. }
			| Reply::Image { pane, .. }
			| Reply::Exited { pane, .. }
			| Reply::Failed { pane, .. }
			| Reply::KeepOpen { pane, .. }
			| Reply::PasswordInput { pane, .. }
			| Reply::PromptValues { pane, .. }
			| Reply::PromptConfig { pane, .. }
			| Reply::Waking { pane, .. }
			| Reply::SurfaceChunk { pane, .. }
			| Reply::SurfaceSearch { pane, .. }
			| Reply::SleepState { pane, .. }
			| Reply::LensView { pane, .. } => pane,
			_ => return Ok(Step::default()),
		};
		Ok(if self.live.contains(&pane) {
			Step { down: vec![payload], up: Vec::new() }
		} else {
			Step::default()
		})
	}

	/// What the browser's message `payload` leads to.
	///
	/// # Errors
	/// When it does not start with a window's hello, or its page is too old.
	fn request(&mut self, payload: Bytes) -> io::Result<Step> {
		let broken = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidData, why.to_owned()));
		let request = match Request::decode(payload) {
			Ok(request) => request,
			Err(_) if self.greeted => return Ok(Step::default()),
			Err(_) => return broken("a request before the hello"),
		};
		if !self.greeted {
			let Request::Hello { version, kind: ClientKind::Window, .. } = request else {
				return broken("a browser says hello as a window first");
			};
			if version < LEVEL {
				return broken("this page is too old to watch a session; reload it");
			}
			self.greeted = true;
			let hello = Request::Hello {
				version:  version.min(wire::VERSION),
				identity: None,
				kind:     ClientKind::Window,
				window:   String::new(),
				fresh:    false,
				every:    true,
			};
			// It shows nothing as far as the panes' programs and the user's
			// notifications go: a viewer neither acknowledges frames nor
			// answers an agent.
			return Ok(Step {
				down: Vec::new(),
				up:   vec![hello, Request::Shown { panes: Vec::new() }],
			});
		}
		Ok(match request {
			Request::Hello { .. } => return broken("a viewer says hello once"),
			Request::Sync { pane, epoch, have } if self.panes.contains(&pane) => {
				// The browser missed output dropped here: only a whole screen
				// brings it up to date.
				let have = have.filter(|_| self.live.contains(&pane));
				Step::ask(Request::Sync { pane, epoch, have })
			},
			Request::Sync { pane, .. } => Step::tell(&Reply::Synced {
				pane,
				seq: 0,
				lines: 0,
				replayed: false,
				gone: true,
				generation: 0,
				child_pid: None,
			}),
			Request::HistoryPage { pane, before, generation, request, .. }
				if !self.panes.contains(&pane) =>
			{
				Step::tell(&Reply::History {
					pane,
					cols: 0,
					bytes: Bytes::new(),
					top: before,
					more: false,
					generation,
					request,
				})
			},
			Request::Blobs { pane, .. }
			| Request::SurfaceChunk { pane, .. }
			| Request::SurfaceSearch { pane, .. }
				if !self.panes.contains(&pane) =>
			{
				Step::default()
			},
			// Credit for a pane that just left the session is still owed.
			Request::HistoryPage { .. }
			| Request::Blobs { .. }
			| Request::SurfaceChunk { .. }
			| Request::SurfaceSearch { .. }
			| Request::PaneCredit { .. } => Step::ask(request),
			// Taken, so the page stops waiting, then put back as it was.
			Request::SwapLayout { id, .. } => {
				let taken = Reply::LayoutSwapped { id, swapped: true, revision: 0 };
				let mut step = Step::tell(&taken);
				step.down.push(self.structure().encode().into());
				step
			},
			_ => Step::default(),
		})
	}
}

/// A viewer and the daemon's side of its connection. One lock covers taking a
/// message and passing on what it leads to, so both directions' messages
/// reach the browser in the order the [`Viewer`] went through them.
struct Link<W> {
	/// What it may see.
	viewer: Viewer,
	/// Requests to the daemon.
	daemon: W,
}

/// Takes one message through `link`'s viewer (`step`) and passes on what it
/// leads to.
async fn pass<W: AsyncWrite + Unpin + Send + 'static>(
	link: &Arc<Mutex<Link<W>>>,
	writer: &ws::Writer,
	step: impl FnOnce(&mut Viewer) -> io::Result<Step> + Send + 'static,
) -> io::Result<()> {
	let mut held = Arc::clone(link).lock_owned().await;
	let (mut held, step) = compute(move || {
		let step = step(&mut held.viewer);
		(held, step)
	})
	.await?;
	let Step { down, up } = step?;
	for request in up {
		wire::write_frame_async(&mut held.daemon, &request.frame()?).await?;
	}
	for payload in down {
		writer.frame(payload).await?;
	}
	Ok(())
}

/// Relays between a viewer's browser and the daemon until either leaves or
/// session `session` ends, letting through what [`Viewer`] does.
pub(super) async fn relay(
	mut browser: ws::Reader<BufReader<OwnedReadHalf>>,
	writer: &Arc<ws::Writer>,
	daemon: Stream,
	session: String,
) -> io::Result<()> {
	let (mut input, daemon) = tokio::io::split(transport::into_async(daemon)?);
	let link = Arc::new(Mutex::new(Link { viewer: Viewer::new(session), daemon }));
	let down = async {
		while let Ok(payload) = wire::read_frame_async(&mut input).await {
			pass(&link, writer, move |viewer| viewer.reply(payload.into())).await?;
		}
		writer
			.close(ws::GOING_AWAY, "the session daemon stopped")
			.await;
		Ok(())
	};
	let up = async {
		while let Some(message) = browser.receive().await? {
			let payload = super::framed(message)?.slice(4..);
			pass(&link, writer, move |viewer| viewer.request(payload)).await?;
		}
		Ok(())
	};
	tokio::select! {
		result = down => result,
		result = up => result,
	}
}
