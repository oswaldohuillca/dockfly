//! Multipart uploads read with bounded memory, shared by the site deployments and the restore.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use axum::body::{BodyDataStream, Bytes};
use axum::extract::Multipart;
use axum::extract::multipart::{Field, MultipartError};
use futures_util::{Stream, StreamExt, stream};

/// How much of a refused upload is still read, and for how long: closing the connection with
/// unread data would reset it, and the client would lose the answer. (Go waits 500 ms.)
const DRAIN_BYTES: usize = 16 << 20;
const DRAIN_TIME: Duration = Duration::from_secs(5);

/// How much may come before the content of a part (the previous boundary and the headers), which
/// multer holds in memory.
const MAX_PART_HEAD: usize = 1 << 20;

pub(super) type SharedBody = Arc<Mutex<BodyDataStream>>;

/// The rest of a body, whoever read its beginning.
pub(super) fn shared(body: &SharedBody) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + use<> {
    let body = body.clone();
    stream::poll_fn(move |cx| body.lock().expect("body lock").poll_next_unpin(cx))
}

/// Reads what is left of a refused upload, up to `DRAIN_BYTES` and `DRAIN_TIME`.
pub(super) async fn drain(body: &SharedBody) {
    let mut rest = shared(body);
    let mut left = DRAIN_BYTES;
    let drain = async {
        while let Some(Ok(chunk)) = rest.next().await
            && chunk.len() < left
        {
            left -= chunk.len();
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIME, drain).await;
}

/// Hands an upload's body to multer, which on every call takes all it can get before it looks at
/// what it already holds. Here it only gets a chunk when it can't go on without one, so what
/// it holds stays small however many parts there are.
pub(super) struct Feed {
    /// Whether the next chunk may go through.
    open: AtomicBool,
    /// How much may still go through before asking for more is an error.
    budget: AtomicUsize,
}

impl Feed {
    pub(super) fn new() -> Arc<Feed> {
        Arc::new(Feed { open: AtomicBool::new(false), budget: AtomicUsize::new(MAX_PART_HEAD) })
    }

    pub(super) fn stream(
        self: &Arc<Self>,
        body: &SharedBody,
    ) -> impl Stream<Item = Result<Bytes, axum::Error>> + Send + use<> {
        let (feed, mut body) = (self.clone(), shared(body));
        stream::poll_fn(move |cx| {
            if !feed.open.load(Relaxed) {
                return Poll::Pending; // `read` polls again
            }
            let left = feed.budget.load(Relaxed);
            if left == 0 {
                return Poll::Ready(Some(Err(axum::Error::new("the headers of a part are too large"))));
            }
            let next = ready!(body.poll_next_unpin(cx));
            feed.open.store(false, Relaxed);
            if let Some(Ok(chunk)) = &next {
                feed.budget.store(left.saturating_sub(chunk.len()), Relaxed);
            }
            Poll::Ready(next)
        })
    }

    /// Runs one of multer's reads, first with what it holds and then with one more chunk at a time.
    async fn read<T>(&self, read: impl Future<Output = T>) -> T {
        let mut read = pin!(read);
        poll_fn(|cx| {
            self.open.store(false, Relaxed);
            if let Poll::Ready(v) = read.as_mut().poll(cx) {
                return Poll::Ready(v);
            }
            self.open.store(true, Relaxed);
            let result = read.as_mut().poll(cx);
            // Still open: the body has nothing yet, and will wake the task when it does.
            if result.is_pending() && !self.open.load(Relaxed) {
                cx.waker().wake_by_ref();
            }
            result
        })
        .await
    }

    /// The next part. What comes before its content has a limit; the content has its own.
    pub(super) async fn part<'a>(&self, form: &'a mut Multipart) -> Result<Option<Field<'a>>, MultipartError> {
        self.budget.store(MAX_PART_HEAD, Relaxed);
        let part = self.read(form.next_field()).await;
        self.budget.store(usize::MAX, Relaxed);
        part
    }

    pub(super) async fn chunk(&self, part: &mut Field<'_>) -> Result<Option<Bytes>, MultipartError> {
        self.read(part.chunk()).await
    }
}
