//! Prompt attribution shared by native agent sends and terminal input.

use std::borrow::Cow;

use serde::Serialize;

/// The `sender` object in a native `send` event or a versioned text prefix.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Sender<'a> {
	/// A prompt from Carly.
	Carly,
	/// A prompt from a window plugin.
	Plugin {
		/// The plugin's manifest id, not its display name.
		id: Cow<'a, str>,
	},
	/// Marked CLI input originating in a block of the same daemon.
	Block {
		/// The sending block's daemon id, serialized as a decimal string.
		#[serde(serialize_with = "decimal")]
		id: u64,
	},
	/// Marked CLI input with no known block in the same daemon.
	Cli,
}

fn decimal<S: serde::Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
	serializer.collect_str(id)
}

impl Sender<'_> {
	/// Keeps attribution after the sender's VM or input call has gone away.
	fn into_owned(self) -> Sender<'static> {
		match self {
			Self::Carly => Sender::Carly,
			Self::Plugin { id } => Sender::Plugin { id: Cow::Owned(id.into_owned()) },
			Self::Block { id } => Sender::Block { id },
			Self::Cli => Sender::Cli,
		}
	}

	/// Prefixes the sender without changing the prompt body or adding a newline.
	pub fn mark(&self, text: &str) -> String {
		const PREFIX: &[u8] = b"[tern-prompt:v1 ";
		let mut out = Vec::with_capacity(PREFIX.len() + 64 + text.len());
		out.extend_from_slice(PREFIX);
		serde_json::to_writer(&mut out, self).expect("sender serializes to JSON");
		out.extend_from_slice(b"] ");
		out.extend_from_slice(text.as_bytes());
		String::from_utf8(out).expect("sender JSON and prompt are UTF-8")
	}
}

/// A window-owned prompt and its attribution, kept together until delivery.
pub struct Queued {
	/// Original prompt text, before any transport-specific framing.
	pub text:   String,
	/// The automated sender, absent for submissions made by the user.
	pub sender: Option<Sender<'static>>,
}

impl Queued {
	/// Retains the prompt and sender for delivery once the target is ready.
	pub fn new(text: String, sender: Option<Sender<'_>>) -> Self {
		Self { text, sender: sender.map(Sender::into_owned) }
	}
}
