//! Message bodies: `ByteStream` for what is read, `Parts` for one in hand, `OutgoingBody` for what is written.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::ops::Range;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use bytes::{Bytes, BytesMut};
use http_body::{Body, Frame, SizeHint};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

use crate::error::{Error, Result};
use crate::js;

/// Where a `ByteStream` gets its chunks. Dropping the source cancels it: a network one closes its connection.
pub trait ByteSource {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>>;
}

/// A body being received, read chunk by chunk; nothing is read ahead of the reader beyond a socket buffer.
///
/// It stands for the web `ReadableStream` of the sample's responses and for the request it iterates. `cancel()`
/// is `drop`.
pub struct ByteStream(Box<dyn ByteSource>);

impl ByteStream {
    pub fn new(source: impl ByteSource + 'static) -> Self {
        Self(Box::new(source))
    }

    pub fn empty() -> Self {
        Self::from_chunks(Vec::<Bytes>::new())
    }

    /// A body already in hand.
    pub fn from_chunks<B: Into<Bytes>>(chunks: impl IntoIterator<Item = B>) -> Self {
        Self::new(Chunks(chunks.into_iter().map(Into::into).collect()))
    }

    /// A stream fed by hand, for tests and for code that produces a body: dropping the sender ends it.
    pub fn channel() -> (mpsc::UnboundedSender<Result<Bytes>>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Self::new(rx))
    }

    /// `chunks` first, then the rest of `self`; for a body that was read ahead.
    pub fn preceded_by(self, chunks: Vec<Bytes>) -> Self {
        Self::new(Preceded { first: chunks.into(), rest: self })
    }

    /// The next chunk, `None` at the end. After an error the stream is over.
    pub async fn next(&mut self) -> Option<Result<Bytes>> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        self.0.poll_next(cx)
    }

    /// Read to the end.
    pub async fn bytes(mut self) -> Result<Bytes> {
        let Some(first) = self.next().await else { return Ok(Bytes::new()) };
        let first = first?;
        let mut all: Option<BytesMut> = None;
        while let Some(chunk) = self.next().await {
            all.get_or_insert_with(|| BytesMut::from(&first[..])).extend_from_slice(&chunk?);
        }
        Ok(all.map_or(first, BytesMut::freeze))
    }

    /// Read to the end as text.
    pub async fn text(self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }

    /// Read to the end and parse.
    pub async fn json(self) -> Result<Value> {
        js::parse_bytes(&self.bytes().await?)
    }
}

impl std::fmt::Debug for ByteStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ByteStream")
    }
}

struct Chunks(VecDeque<Bytes>);

impl ByteSource for Chunks {
    fn poll_next(&mut self, _cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        Poll::Ready(self.0.pop_front().map(Ok))
    }
}

struct Preceded {
    first: VecDeque<Bytes>,
    rest: ByteStream,
}

impl ByteSource for Preceded {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        match self.first.pop_front() {
            Some(chunk) => Poll::Ready(Some(Ok(chunk))),
            None => self.rest.poll_next(cx),
        }
    }
}

impl ByteSource for mpsc::UnboundedReceiver<Result<Bytes>> {
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes>>> {
        self.poll_recv(cx)
    }
}

/// A body in hand, in one piece or in several: an edited copy of a body shares with it the bytes around the edits.
#[derive(Clone, Debug, Default)]
pub struct Parts(Vec<Bytes>);

impl Parts {
    pub fn len(&self) -> usize {
        self.0.iter().map(Bytes::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Bytes> {
        self.0.iter()
    }

    /// Whether this is `whole` itself, not a copy of it.
    pub fn is_just(&self, whole: &Bytes) -> bool {
        match self.0.as_slice() {
            [] => whole.is_empty(),
            [one] => one.as_ptr() == whole.as_ptr() && one.len() == whole.len(),
            _ => false,
        }
    }

    /// How many of the bytes are not a part of `other`.
    pub fn apart_from(&self, other: &Bytes) -> usize {
        self.0.iter().filter(|part| !other.as_ptr_range().contains(&part.as_ptr())).map(Bytes::len).sum()
    }

    /// The body in one piece; a copy when it has more.
    pub fn whole(&self) -> Bytes {
        match self.0.as_slice() {
            [] => Bytes::new(),
            [one] => one.clone(),
            parts => parts.concat().into(),
        }
    }

    /// The bytes in `range`, shared.
    pub fn slice(&self, range: Range<usize>) -> Parts {
        let mut parts = Vec::new();
        let mut at = 0;
        for part in &self.0 {
            let within = |i: usize| i.saturating_sub(at).min(part.len());
            parts.push(part.slice(within(range.start)..within(range.end).max(within(range.start))));
            at += part.len();
        }
        Self::from_iter(parts)
    }

    /// The body with `with` in the place of as many bytes from `at` on; everything else stays shared.
    pub fn overwritten(&self, at: usize, with: Bytes) -> Parts {
        let after = self.slice(at + with.len()..usize::MAX);
        self.slice(0..at).0.into_iter().chain([with]).chain(after.0).collect()
    }
}

impl FromIterator<Bytes> for Parts {
    fn from_iter<I: IntoIterator<Item = Bytes>>(parts: I) -> Self {
        Self(parts.into_iter().filter(|part| !part.is_empty()).collect())
    }
}

impl<T> From<T> for Parts
where
    Bytes: From<T>,
{
    fn from(body: T) -> Self {
        Self::from_iter([Bytes::from(body)])
    }
}

/// Bytes a writer may have waiting before `write` holds it back (Node's writable high-water mark).
const HIGH_WATER_MARK: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Ended,
    Destroyed,
}

/// The queue between a response handle and the connection that sends it.
pub(super) struct BodyQueue {
    chunks: RefCell<VecDeque<Bytes>>,
    buffered: Cell<usize>,
    state: Cell<State>,
    /// The connection's waker while it waits for a chunk.
    reader: RefCell<Option<Waker>>,
    /// Wakes writers when the queue empties and everyone when the body is over.
    changed: Notify,
    /// The connection has let go of the body: sent whole, or gone.
    pub closed: Cell<bool>,
    /// Closed before the body was sent whole.
    pub aborted: Cell<bool>,
}

impl BodyQueue {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            chunks: RefCell::default(),
            buffered: Cell::new(0),
            state: Cell::new(State::Open),
            reader: RefCell::new(None),
            changed: Notify::new(),
            closed: Cell::new(false),
            aborted: Cell::new(false),
        })
    }

    fn wake_reader(&self) {
        if let Some(waker) = self.reader.borrow_mut().take() {
            waker.wake();
        }
    }

    pub fn push(&self, chunk: Bytes) {
        if chunk.is_empty() || self.closed.get() || self.state.get() != State::Open {
            return;
        }
        self.buffered.set(self.buffered.get() + chunk.len());
        self.chunks.borrow_mut().push_back(chunk);
        self.wake_reader();
    }

    pub fn finish(&self, state_is_error: bool) {
        if self.state.get() == State::Open || state_is_error {
            self.state.set(if state_is_error { State::Destroyed } else { State::Ended });
        }
        self.wake_reader();
        self.changed.notify_waiters();
    }

    /// Resolves once the queue is below the high-water mark or nobody takes from it any more.
    pub async fn drained(&self) {
        if self.buffered.get() < HIGH_WATER_MARK {
            return;
        }
        loop {
            let changed = self.changed.notified();
            if self.closed.get() || self.state.get() == State::Destroyed || self.buffered.get() == 0 {
                return;
            }
            changed.await;
        }
    }

    pub async fn wait_closed(&self) {
        loop {
            let changed = self.changed.notified();
            if self.closed.get() {
                return;
            }
            changed.await;
        }
    }

    /// The client left; not an end of ours, whole or cut.
    pub fn departed(&self) -> bool {
        self.closed.get() && self.aborted.get() && self.state.get() != State::Destroyed
    }

    /// The connection is done with this message.
    pub fn close(&self, aborted: bool) {
        if !self.closed.replace(true) {
            self.aborted.set(aborted);
            self.chunks.borrow_mut().clear();
            self.buffered.set(0);
        }
        self.changed.notify_waiters();
    }
}

/// What hyper sends: a queue filled by a handler, bytes in hand, or another body passed through.
pub(super) enum OutgoingBody {
    Empty,
    /// What is left of a body in hand.
    Parts(VecDeque<Bytes>),
    Stream(ByteStream),
    Queue(QueueBody),
}

pub(super) struct QueueBody {
    queue: Rc<BodyQueue>,
    /// Given one more turn to flush before the error that cuts the connection.
    flushed: bool,
    complete: bool,
}

impl QueueBody {
    pub fn new(queue: Rc<BodyQueue>) -> Self {
        Self { queue, flushed: false, complete: false }
    }
}

impl Drop for QueueBody {
    fn drop(&mut self) {
        // hyper drops the body right after the last chunk when that is known to be the last.
        let sent = self.queue.state.get() == State::Ended && self.queue.chunks.borrow().is_empty();
        self.queue.close(!(self.complete || sent));
    }
}

impl From<Parts> for OutgoingBody {
    fn from(body: Parts) -> Self {
        if body.is_empty() { Self::Empty } else { Self::Parts(body.0.into()) }
    }
}

impl Body for OutgoingBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>>>> {
        match self.get_mut() {
            Self::Empty => Poll::Ready(None),
            Self::Parts(parts) => Poll::Ready(parts.pop_front().map(|part| Ok(Frame::data(part)))),
            Self::Stream(stream) => stream.poll_next(cx).map(|next| next.map(|chunk| chunk.map(Frame::data))),
            Self::Queue(body) => {
                if let Some(chunk) = body.queue.chunks.borrow_mut().pop_front() {
                    body.queue.buffered.set(body.queue.buffered.get() - chunk.len());
                    if body.queue.buffered.get() == 0 {
                        body.queue.changed.notify_waiters();
                    }
                    return Poll::Ready(Some(Ok(Frame::data(chunk))));
                }
                match body.queue.state.get() {
                    State::Open => {
                        *body.queue.reader.borrow_mut() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                    State::Ended => {
                        body.complete = true;
                        Poll::Ready(None)
                    }
                    State::Destroyed if !body.flushed => {
                        body.flushed = true;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                    State::Destroyed => Poll::Ready(Some(Err(Error::new("response destroyed")))),
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Parts(parts) => parts.is_empty(),
            // Not known before the end is read, as in Node: an empty body behind `writeHead` goes out chunked.
            Self::Stream(_) | Self::Queue(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Empty => SizeHint::with_exact(0),
            Self::Parts(parts) => SizeHint::with_exact(parts.iter().map(|part| part.len() as u64).sum()),
            Self::Stream(_) | Self::Queue(_) => SizeHint::default(),
        }
    }
}
