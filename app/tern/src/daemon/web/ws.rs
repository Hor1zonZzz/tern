//! WebSocket (RFC 6455), the server's side over an asynchronous TCP stream:
//! the handshake's accept key, messages in ([`Reader`]: masked, possibly
//! fragmented, pings answered, a close echoed) and out ([`Writer`]: one
//! unmasked frame each, serialized by its sending task). The handshake offers
//! no extensions or subprotocols, so none apply.

use std::{
	io::{self, IoSlice},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use sha1::{Digest as _, Sha1};
use stencil_encoding::base64::{Engine as _, STANDARD};
use tokio::{
	io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
	net::tcp::OwnedWriteHalf,
	sync::Notify,
};

/// What the accept key hashes after the client's key.
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// A continuation frame.
const CONTINUATION: u8 = 0x0;
/// A text frame.
const TEXT: u8 = 0x1;
/// A binary frame.
const BINARY: u8 = 0x2;
/// A close frame.
const CLOSE: u8 = 0x8;
/// A ping.
const PING: u8 = 0x9;
/// A pong.
const PONG: u8 = 0xa;

/// Close code: done.
pub(super) const NORMAL: u16 = 1000;
/// Close code: this end is going away (the daemon stopped).
pub(super) const GOING_AWAY: u16 = 1001;
/// Close code: the peer broke the framing.
const PROTOCOL_ERROR: u16 = 1002;
/// Close code: a message of a kind this endpoint does not take.
pub(super) const UNSUPPORTED: u16 = 1003;
/// Close code: a text message that is not UTF-8.
const INVALID_TEXT: u16 = 1007;
/// Close code: a message breaking this endpoint's rules.
pub(super) const POLICY: u16 = 1008;
/// Close code: a message larger than this endpoint takes.
const TOO_BIG: u16 = 1009;

/// Bytes masked or UTF-8 checked inline before using the CPU pool.
const INLINE_BYTES: usize = 64 << 10;

/// The `Sec-WebSocket-Accept` answering a `Sec-WebSocket-Key`.
pub(super) fn accept(key: &str) -> String {
	let mut sha = Sha1::new();
	sha.update(key.trim().as_bytes());
	sha.update(GUID);
	STANDARD.encode(sha.finalize())
}

/// A whole message from the peer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Message {
	/// A text message.
	Text(String),
	/// A binary message.
	Binary(Vec<u8>),
}

/// The sending half: each message one frame, serialized by one task.
pub(super) struct Writer {
	/// Frames waiting for the sending task.
	out:  flume::Sender<Frame>,
	/// Cancels pending reads and writes when the connection ends.
	stop: Arc<Stop>,
}

/// A cancellation flag whose notification wakes every connection task.
struct Stop {
	/// Once set, the connection never starts more I/O.
	stopped: AtomicBool,
	/// Wakes readers and the sending task together.
	notify:  Notify,
}

impl Stop {
	/// Ends the connection and wakes every waiter.
	fn stop(&self) {
		self.stopped.store(true, Ordering::Release);
		self.notify.notify_waiters();
	}

	/// Waits without losing a stop between registration and inspection.
	async fn wait(&self) {
		let notified = self.notify.notified();
		tokio::pin!(notified);
		notified.as_mut().enable();
		if !self.stopped.load(Ordering::Acquire) {
			notified.await;
		}
	}
}

/// A frame and where its completed write is acknowledged.
struct Frame {
	/// Its opcode.
	opcode:     u8,
	/// Its prefix, followed by its payload.
	prefix:     [u8; 4],
	/// Bytes used in the prefix.
	prefix_len: usize,
	/// The message bytes.
	payload:    bytes::Bytes,
	/// Reports when the complete frame has been written.
	done:       flume::Sender<io::Result<()>>,
}

impl Writer {
	/// Sends frames on `stream` through a task of the shared user runtime.
	pub(super) fn new(mut stream: OwnedWriteHalf) -> Self {
		let (out, frames) = flume::bounded::<Frame>(1);
		let stop = Arc::new(Stop { stopped: AtomicBool::new(false), notify: Notify::new() });
		let finished = Arc::clone(&stop);
		stencil_os::io(stencil_thread::Qos::User).spawn(async move {
			let mut closed = false;
			loop {
				let frame = tokio::select! {
					() = finished.wait() => break,
					frame = frames.recv_async() => match frame {
						Ok(frame) => frame,
						Err(_) => break,
					},
				};
				if closed {
					let _ = frame.done.send(Err(io::Error::new(
						io::ErrorKind::BrokenPipe,
						stencil_i18n::tr!("daemon.web_ws.websocket_closed",).into_owned(),
					)));
					continue;
				}
				closed = frame.opcode == CLOSE;
				let writing = async {
					let len = frame.prefix_len + frame.payload.len();
					let mut head = [0; 10];
					head[0] = 0x80 | frame.opcode;
					let head_len = if len < 126 {
						head[1] = len as u8;
						2
					} else if let Ok(len) = u16::try_from(len) {
						head[1] = 126;
						head[2..4].copy_from_slice(&len.to_be_bytes());
						4
					} else {
						head[1] = 127;
						head[2..].copy_from_slice(&(len as u64).to_be_bytes());
						10
					};
					let mut parts = [
						IoSlice::new(&head[..head_len]),
						IoSlice::new(&frame.prefix[..frame.prefix_len]),
						IoSlice::new(&frame.payload),
					];
					let mut parts = &mut parts[..];
					while !parts.is_empty() {
						let wrote =
							tokio::time::timeout(super::WRITE_STALL, stream.write_vectored(parts))
								.await
								.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?;
						match wrote {
							Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
							Ok(n) => IoSlice::advance_slices(&mut parts, n),
							Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
							Err(error) => return Err(error),
						}
					}
					Ok(())
				};
				let result = tokio::select! {
					() = finished.wait() => break,
					result = writing => result,
				};
				let failed = result.is_err();
				let _ = frame.done.send(result);
				if failed {
					break;
				}
			}
			finished.stop();
		});
		Self { out, stop }
	}

	/// Sends a text message.
	pub(super) async fn text(&self, text: String) -> io::Result<()> {
		self.send(TEXT, &[], text.into()).await
	}

	/// Sends a daemon payload with its little-endian wire length prefix.
	pub(super) async fn frame(&self, payload: bytes::Bytes) -> io::Result<()> {
		let len = u32::try_from(payload.len()).map_err(|_| {
			io::Error::other(stencil_i18n::tr!("daemon.web_ws.frame_too_large",).into_owned())
		})?;
		self.send(BINARY, &len.to_le_bytes(), payload).await
	}

	/// Sends a close, cutting the reason to fit a control frame.
	pub(super) async fn close(&self, code: u16, reason: &str) {
		let mut end = reason.len().min(123);
		while !reason.is_char_boundary(end) {
			end -= 1;
		}
		let _ = self
			.send(CLOSE, &code.to_be_bytes(), bytes::Bytes::copy_from_slice(&reason.as_bytes()[..end]))
			.await;
	}

	/// Cancels the connection's pending reads and writes.
	pub(super) fn shutdown(&self) {
		self.stop.stop();
	}

	/// Resolves when either half of the connection stops.
	pub(super) async fn stopped(&self) {
		self.stop.wait().await;
	}

	/// Queues one complete frame and waits for its write.
	async fn send(&self, opcode: u8, prefix: &[u8], payload: bytes::Bytes) -> io::Result<()> {
		let prefix_len = prefix.len();
		let mut inline = [0; 4];
		inline[..prefix_len].copy_from_slice(prefix);
		let (done, written) = flume::bounded(1);
		let sending = async {
			self
				.out
				.send_async(Frame { opcode, prefix: inline, prefix_len, payload, done })
				.await
				.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
			written
				.recv_async()
				.await
				.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?
		};
		tokio::select! {
			result = sending => result,
			() = self.stopped() => Err(io::ErrorKind::BrokenPipe.into()),
		}
	}
}

/// The receiving half: whole messages of at most `limit` bytes; pings are
/// answered and a close echoed through the [`Writer`].
pub(super) struct Reader<R> {
	/// The connection.
	stream: R,
	/// Where pongs and closes go.
	writer: Arc<Writer>,
	/// The largest message taken.
	limit:  usize,
}

impl<R: AsyncRead + Unpin + Send> Reader<R> {
	/// Messages from `stream` of at most `limit` bytes, answering on
	/// `writer`.
	pub(super) const fn new(stream: R, writer: Arc<Writer>, limit: usize) -> Self {
		Self { stream, writer, limit }
	}

	/// The next message; `None` once the peer closed (its close echoed).
	///
	/// # Errors
	/// When the stream fails or ends, or the peer breaks the protocol or
	/// sends more than the limit (closed with the matching code first).
	pub(super) async fn receive(&mut self) -> io::Result<Option<Message>> {
		let writer = Arc::clone(&self.writer);
		tokio::select! {
			result = self.receive_message() => result,
			() = writer.stopped() => Err(io::ErrorKind::BrokenPipe.into()),
		}
	}

	/// Assembles a message, answering intervening control frames.
	async fn receive_message(&mut self) -> io::Result<Option<Message>> {
		// The data message being assembled: its opcode and payload so far.
		let mut message: Option<(u8, Vec<u8>)> = None;
		loop {
			let mut head = [0; 2];
			self.stream.read_exact(&mut head).await?;
			let fin = head[0] & 0x80 != 0;
			let opcode = head[0] & 0x0f;
			if head[0] & 0x70 != 0 {
				return self.fail(PROTOCOL_ERROR, "reserved bits are set").await;
			}
			if head[1] & 0x80 == 0 {
				return self
					.fail(PROTOCOL_ERROR, "a client frame must be masked")
					.await;
			}
			let len = match head[1] & 0x7f {
				126 => {
					let mut len = [0; 2];
					self.stream.read_exact(&mut len).await?;
					u64::from(u16::from_be_bytes(len))
				},
				127 => {
					let mut len = [0; 8];
					self.stream.read_exact(&mut len).await?;
					u64::from_be_bytes(len)
				},
				len => u64::from(len),
			};
			let mut mask = [0; 4];
			self.stream.read_exact(&mut mask).await?;
			if opcode & 0x08 != 0 {
				if !fin || len > 125 {
					return self
						.fail(PROTOCOL_ERROR, "a control frame is short and whole")
						.await;
				}
				let mut payload = [0; 125];
				let payload = &mut payload[..len as usize];
				self.stream.read_exact(payload).await?;
				unmask(payload, mask);
				match opcode {
					CLOSE => {
						let code = payload
							.first_chunk()
							.map_or(NORMAL, |&c| u16::from_be_bytes(c));
						self.writer.close(code, "").await;
						return Ok(None);
					},
					PING => {
						self
							.writer
							.send(PONG, &[], bytes::Bytes::copy_from_slice(payload))
							.await?;
					},
					PONG => {},
					_ => return self.fail(PROTOCOL_ERROR, "an unknown control frame").await,
				}
				continue;
			}
			let (kind, mut payload) = match (opcode, message.take()) {
				(CONTINUATION, Some(started)) => started,
				(TEXT | BINARY, None) => (opcode, Vec::new()),
				(CONTINUATION, None) => {
					return self
						.fail(PROTOCOL_ERROR, "a continuation without a message")
						.await;
				},
				(TEXT | BINARY, Some(_)) => {
					return self.fail(PROTOCOL_ERROR, "a message inside another").await;
				},
				_ => return self.fail(PROTOCOL_ERROR, "an unknown data frame").await,
			};
			let start = payload.len();
			if len > (self.limit - start) as u64 {
				return self.fail(TOO_BIG, "the message is too large").await;
			}
			// Grows as bytes arrive, not as the header claims.
			let read = (&mut self.stream)
				.take(len)
				.read_to_end(&mut payload)
				.await?;
			if read as u64 != len {
				return Err(io::ErrorKind::UnexpectedEof.into());
			}
			if payload.len() - start > INLINE_BYTES {
				payload = super::compute(move || {
					unmask(&mut payload[start..], mask);
					payload
				})
				.await?;
			} else {
				unmask(&mut payload[start..], mask);
			}
			if !fin {
				message = Some((kind, payload));
				continue;
			}
			return match kind {
				TEXT => {
					let text = if payload.len() > INLINE_BYTES {
						super::compute(move || String::from_utf8(payload)).await?
					} else {
						String::from_utf8(payload)
					};
					match text {
						Ok(text) => Ok(Some(Message::Text(text))),
						Err(_) => {
							self
								.fail(INVALID_TEXT, "a text message must be UTF-8")
								.await
						},
					}
				},
				_ => Ok(Some(Message::Binary(payload))),
			};
		}
	}

	/// Closes with `code` for `why` and fails with it.
	#[expect(
		clippy::needless_pass_by_ref_mut,
		reason = "a shared borrow held across .await would require the reader to be Sync"
	)]
	async fn fail<T>(&mut self, code: u16, why: &str) -> io::Result<T> {
		self.writer.close(code, why).await;
		Err(io::Error::new(io::ErrorKind::InvalidData, why.to_owned()))
	}
}

/// Undoes the client's masking of `bytes`.
fn unmask(bytes: &mut [u8], mask: [u8; 4]) {
	for (byte, m) in bytes.iter_mut().zip(mask.iter().cycle()) {
		*byte ^= m;
	}
}

#[cfg(test)]
mod tests {
	use tokio::net::{TcpListener, TcpStream};

	use super::*;

	#[test]
	fn the_accept_key_is_the_rfc_example() {
		assert_eq!(accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
	}

	/// A masked client frame.
	fn client_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
		let mask = [0x12, 0x34, 0x56, 0x78];
		let mut frame = vec![(u8::from(fin) << 7) | opcode];
		match payload.len() {
			n if n < 126 => frame.push(0b1000_0000 | n as u8),
			n => {
				frame.push(0b1000_0000 | 0x7e);
				frame.extend_from_slice(&(n as u16).to_be_bytes());
			},
		}
		frame.extend_from_slice(&mask);
		frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
		frame
	}

	/// A writer on a connected socket whose other end is returned.
	async fn writer() -> (Arc<Writer>, TcpStream) {
		let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
		let peer = TcpStream::connect(listener.local_addr().expect("an address"))
			.await
			.expect("connects");
		let (ours, _) = listener.accept().await.expect("accepts");
		let (_, out) = ours.into_split();
		(Arc::new(Writer::new(out)), peer)
	}

	#[tokio::test(flavor = "current_thread")]
	async fn fragments_join_around_an_answered_ping_and_a_close_ends_the_stream() {
		let (writer, mut peer) = writer().await;
		let mut bytes = client_frame(false, TEXT, b"hel");
		bytes.extend(client_frame(true, PING, b"hi"));
		bytes.extend(client_frame(true, CONTINUATION, "lo, wörld".as_bytes()));
		bytes.extend(client_frame(true, BINARY, &[7; 300]));
		bytes.extend(client_frame(true, CLOSE, &NORMAL.to_be_bytes()));
		let mut reader = Reader::new(&bytes[..], Arc::clone(&writer), 1 << 20);
		assert_eq!(
			reader.receive().await.expect("a message"),
			Some(Message::Text("hello, wörld".into()))
		);
		assert_eq!(reader.receive().await.expect("a message"), Some(Message::Binary(vec![7; 300])));
		assert_eq!(reader.receive().await.expect("the close"), None);
		let mut answered = [0; 8];
		peer
			.read_exact(&mut answered)
			.await
			.expect("the pong and the close");
		assert_eq!(answered, [0x80 | PONG, 2, b'h', b'i', 0x80 | CLOSE, 2, 0x03, 0xe8]);
	}

	#[tokio::test(flavor = "current_thread")]
	async fn unmasked_oversized_and_interleaved_messages_are_refused() {
		let (writer, _peer) = writer().await;
		let mut unmasked = client_frame(true, TEXT, b"x");
		unmasked[1] &= 0x7f;
		let oversized = client_frame(true, BINARY, &[0; 200]);
		let mut interleaved = client_frame(false, TEXT, b"a");
		interleaved.extend(client_frame(true, TEXT, b"b"));
		for bytes in [unmasked, oversized, interleaved] {
			let mut reader = Reader::new(&bytes[..], Arc::clone(&writer), 100);
			assert!(reader.receive().await.is_err());
		}
	}
}
