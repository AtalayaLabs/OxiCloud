//! Keep reading a request body nobody wanted, so that the client gets the answer.
//!
//! DAV handlers answer without reading the body when they already know the outcome: `401` from the
//! auth layer, `409` from a `PUT` into a missing collection, `412` from a failed precondition. The
//! HTTP connection then stops reading while the client is still sending, and closes. Depending on
//! timing the client's next write fails or the reset discards the response, so a client built on
//! `hyper` (`reqwest`, for one) intermittently reports `Broken pipe` or `connection closed before
//! message completed` instead of the status, and cannot react to it, for example by creating the
//! missing collection.
//!
//! RFC 9112 §9.6 describes the remedy, a lingering close: go on reading for a while after the
//! response. Here, a body dropped before its end is handed to a background task that reads and
//! discards it. As long as that task holds the body, the connection keeps reading and the response
//! goes out at once. Beyond the budget a connection behaves as it did without this layer.
//!
//! The budget comes in two sizes, because the layer sits outside the auth layers and so also
//! serves callers nobody has authenticated:
//!
//! - [`REFUSED`], short, for a `401`/`403`/`407` and while the response is not known yet.
//! - [`ADMITTED`], longer, for any other status: a caller that passed auth and was turned away for
//!   a reason it can act on, such as a missing parent collection.
//!
//! They differ in time, not in bytes. A `hyper` client goes on writing the whole body at line rate
//! before it looks at the response, so a byte limit below the body size brings the reset back; a
//! 1 MiB limit lost the `401` for a 2.4 MB upload four times in ten. Bytes a client sends reach the
//! server whether it reads them or not, and discarding them costs next to nothing; what a client
//! can hold is a connection, and that is bounded by the total time and by the time between two
//! reads, so a client that trickles bytes cannot hold it for the whole budget either. nginx's
//! `lingering_close` draws the same line.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};

/// How much of an unread body the server reads and discards before closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Budget {
    bytes: u64,
    total: Duration,
    /// Longest wait for the next frame.
    idle: Duration,
}

/// For a caller auth turned away, and while the response is not known yet.
const REFUSED: Budget = Budget {
    bytes: ADMITTED.bytes,
    total: Duration::from_secs(5),
    idle: Duration::from_secs(1),
};

/// For a caller that passed auth. Most clients stop sending as soon as they see the response, so
/// this is rarely reached.
const ADMITTED: Budget = Budget {
    bytes: 64 * 1024 * 1024,
    total: Duration::from_secs(30),
    idle: Duration::from_secs(5),
};

// An unauthenticated caller never gets more than one that passed auth, and holds a connection
// for less time.
const _: () = assert!(
    REFUSED.bytes <= ADMITTED.bytes
        && REFUSED.total.as_millis() < ADMITTED.total.as_millis()
        && REFUSED.idle.as_millis() < ADMITTED.idle.as_millis()
);

/// The budget a response earns for the body left unread behind it.
fn budget_for(status: StatusCode) -> Budget {
    match status {
        StatusCode::UNAUTHORIZED
        | StatusCode::FORBIDDEN
        | StatusCode::PROXY_AUTHENTICATION_REQUIRED => REFUSED,
        _ => ADMITTED,
    }
}

/// Layer for routes that may answer without reading the request body.
/// Place it outside the auth layers, as they answer early too.
pub async fn lingering_body_middleware(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    // The body is usually dropped before the response is returned, so the draining task starts
    // under the small budget and learns the real one through this channel.
    let (verdict_tx, verdict_rx) = watch::channel(None);
    let body = Body::new(LingeringBody {
        inner: Some(body),
        finished: false,
        undecided: REFUSED,
        verdict: verdict_rx,
    });
    let response = next.run(Request::from_parts(parts, body)).await;
    // No receiver left means the body was read to its end or never needed draining.
    let _ = verdict_tx.send(Some(budget_for(response.status())));
    response
}

struct LingeringBody {
    /// `Some` until dropped.
    inner: Option<Body>,
    finished: bool,
    /// Budget until the verdict arrives, and if it never does.
    undecided: Budget,
    verdict: watch::Receiver<Option<Budget>>,
}

impl HttpBody for LingeringBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = Pin::new(inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
            this.finished = true;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), HttpBody::size_hint)
    }
}

impl Drop for LingeringBody {
    fn drop(&mut self) {
        let Some(body) = self.inner.take() else {
            return;
        };
        if self.finished || body.is_end_stream() {
            return;
        }
        // No runtime means shutdown: nothing to wait for.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(drain(body, self.verdict.clone(), self.undecided));
        }
    }
}

/// Read and discard until the end of `body`, an error or the budget. Returns the bytes read.
///
/// Reads under `undecided` until `verdict` names a budget. At a limit of `undecided`, the byte
/// limit or the idle one, it waits for the verdict rather than stop, as the verdict may allow
/// more. The idle time is counted from the last frame against the budget in force, so a verdict
/// that arrives while the client pauses applies to that pause too. A verdict that never comes,
/// because the response was abandoned, leaves `undecided` in force.
async fn drain(
    mut body: Body,
    mut verdict: watch::Receiver<Option<Budget>>,
    undecided: Budget,
) -> u64 {
    let started = Instant::now();
    let mut last_frame = started;
    let mut read = 0u64;
    // false once the sender is gone: no verdict can come any more
    let mut open = true;
    loop {
        let decided = *verdict.borrow_and_update();
        let pending = decided.is_none() && open;
        let budget = decided.unwrap_or(undecided);
        let Some(left) = budget.total.checked_sub(started.elapsed()) else {
            break;
        };
        let idle_left = budget.idle.saturating_sub(last_frame.elapsed());
        if read >= budget.bytes || idle_left.is_zero() {
            if !pending {
                break;
            }
            match timeout(left, verdict.changed()).await {
                Ok(Ok(())) => continue,
                // the sender is gone without a verdict, or the time is up
                _ => break,
            }
        }
        tokio::select! {
            biased;
            changed = verdict.changed(), if pending => {
                if changed.is_err() {
                    open = false;
                }
            }
            frame = timeout(idle_left.min(left), body.frame()) => match frame {
                Ok(Some(Ok(frame))) => {
                    read += frame.data_ref().map_or(0, |d| d.len() as u64);
                    last_frame = Instant::now();
                }
                // end or error
                Ok(_) => break,
                // the client went quiet, or the time is up: the next round decides
                Err(_) => {}
            },
        }
    }
    read
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::put;
    use futures::{StreamExt, stream};
    use std::convert::Infallible;

    const KIB: u64 = 1024;

    /// Answers without reading the body, like `PUT` into a missing collection does.
    async fn refuse() -> StatusCode {
        StatusCode::CONFLICT
    }

    /// Answers without reading the body, like the auth layer does.
    async fn unauthorized() -> StatusCode {
        StatusCode::UNAUTHORIZED
    }

    async fn read_all(body: Bytes) -> String {
        body.len().to_string()
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// `(answers with expected, requests that failed)`, as seen by `hyper`'s client.
    async fn refused_uploads(url: &str, requests: usize, expected: StatusCode) -> (usize, usize) {
        let client = reqwest::Client::new();
        let body = Bytes::from(vec![1u8; 2_400_000]);
        let (mut answered, mut failed) = (0, 0);
        for i in 0..requests {
            match client
                .put(format!("{url}/{i}"))
                .body(body.clone())
                .send()
                .await
            {
                Ok(res) => {
                    assert_eq!(res.status(), expected);
                    answered += 1;
                }
                Err(_) => failed += 1,
            }
        }
        (answered, failed)
    }

    /// A body that never ends: `chunk` bytes per frame, as fast as it is read.
    fn endless(chunk: u64) -> Body {
        Body::from_stream(stream::repeat_with(move || {
            Ok::<_, Infallible>(Bytes::from(vec![0u8; chunk as usize]))
        }))
    }

    fn budget(bytes: u64, total_ms: u64, idle_ms: u64) -> Budget {
        Budget {
            bytes,
            total: Duration::from_millis(total_ms),
            idle: Duration::from_millis(idle_ms),
        }
    }

    // Regression: without the layer, reqwest intermittently saw `Broken pipe` instead of the 409 a
    // PUT into a missing collection answers, so a sync client could not create the parent.
    // client and server need threads of their own: taking turns on one thread, they never race
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_client_gets_the_answer_to_a_request_whose_body_nobody_read() {
        let app = Router::new()
            .route("/{i}", put(refuse))
            .layer(axum::middleware::from_fn(lingering_body_middleware));
        let url = serve(app).await;
        let (answered, failed) = refused_uploads(&url, 200, StatusCode::CONFLICT).await;
        assert_eq!((answered, failed), (200, 0));
    }

    // Regression: a 1 MiB byte limit on the refused budget lost 76 of these 200 401s to the reset,
    // because reqwest writes the whole 2.4 MB body before it reads the response. The refused
    // budget may be short in time, but it must not cut the body off by size.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_anonymous_client_gets_its_401_for_a_large_upload() {
        let app = Router::new()
            .route("/{i}", put(unauthorized))
            .layer(axum::middleware::from_fn(lingering_body_middleware));
        let url = serve(app).await;
        let (answered, failed) = refused_uploads(&url, 200, StatusCode::UNAUTHORIZED).await;
        assert_eq!((answered, failed), (200, 0));
    }

    #[tokio::test]
    async fn a_handler_that_reads_the_body_is_not_affected() {
        let app = Router::new()
            .route("/{i}", put(read_all))
            .layer(axum::middleware::from_fn(lingering_body_middleware));
        let url = serve(app).await;
        let client = reqwest::Client::new();
        for _ in 0..3 {
            let res = client
                .put(format!("{url}/1"))
                .body(vec![1u8; 100_000])
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.text().await.unwrap(),
                "100000",
                "the connection is reused"
            );
        }
    }

    // Guard for the anonymous budget: the layer sits outside auth, and a refusal must not earn the
    // longer budget, or anyone can hold a connection for 30 s per request.
    #[test]
    fn only_a_caller_auth_admitted_earns_the_large_budget() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
        ] {
            assert_eq!(budget_for(status), REFUSED, "{status}");
        }
        for status in [
            StatusCode::CONFLICT,
            StatusCode::PRECONDITION_FAILED,
            StatusCode::NOT_FOUND,
        ] {
            assert_eq!(budget_for(status), ADMITTED, "{status}");
        }
    }

    #[tokio::test]
    async fn draining_stops_at_the_byte_limit_of_the_verdict() {
        let (_tx, rx) = watch::channel(Some(budget(10 * KIB, 5_000, 1_000)));
        let read = drain(endless(KIB), rx, budget(KIB, 5_000, 1_000)).await;
        assert_eq!(read, 10 * KIB);
    }

    #[tokio::test]
    async fn without_a_verdict_the_small_budget_stays_in_force() {
        let (tx, rx) = watch::channel(None);
        drop(tx);
        let read = drain(endless(KIB), rx, budget(2 * KIB, 5_000, 1_000)).await;
        assert_eq!(read, 2 * KIB);
    }

    #[tokio::test]
    async fn a_late_verdict_lifts_the_small_budget() {
        let (tx, rx) = watch::channel(None);
        let draining = tokio::spawn(drain(endless(KIB), rx, budget(2 * KIB, 5_000, 1_000)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(Some(budget(8 * KIB, 5_000, 1_000))).unwrap();
        assert_eq!(draining.await.unwrap(), 8 * KIB);
    }

    /// `chunk` bytes, a pause of `pause_ms`, `chunk` bytes again, and the end.
    fn paused(chunk: u64, pause_ms: u64) -> Body {
        let part = move || Ok::<_, Infallible>(Bytes::from(vec![0u8; chunk as usize]));
        let rest = stream::once(async move {
            tokio::time::sleep(Duration::from_millis(pause_ms)).await;
            part()
        });
        Body::from_stream(stream::once(async move { part() }).chain(rest))
    }

    // Regression (review of #983): the idle wait of the small budget did not listen for the
    // verdict, so a client pausing longer than 1 s lost its 409 although the verdict gives it
    // 5 s. Covers a verdict arriving during the pause and one arriving after the small idle
    // limit has passed; the old drain stopped at the first chunk in both.
    #[tokio::test]
    async fn a_verdict_given_while_the_client_pauses_applies_to_the_pause() {
        for verdict_after_ms in [50, 200] {
            let (tx, rx) = watch::channel(None);
            let draining = tokio::spawn(drain(paused(KIB, 400), rx, budget(u64::MAX, 5_000, 100)));
            tokio::time::sleep(Duration::from_millis(verdict_after_ms)).await;
            tx.send(Some(budget(u64::MAX, 5_000, 2_000))).unwrap();
            assert_eq!(
                draining.await.unwrap(),
                2 * KIB,
                "verdict after {verdict_after_ms} ms"
            );
        }
    }

    #[tokio::test]
    async fn without_a_verdict_a_pause_ends_the_small_budget() {
        let (tx, rx) = watch::channel(None);
        drop(tx);
        let read = drain(paused(KIB, 400), rx, budget(u64::MAX, 5_000, 100)).await;
        assert_eq!(read, KIB);
    }

    #[tokio::test]
    async fn draining_stops_when_the_client_goes_quiet() {
        let first = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"abc")) });
        let stalled = Body::from_stream(first.chain(stream::pending()));
        let (_tx, rx) = watch::channel(Some(budget(u64::MAX, 60_000, 50)));
        let started = std::time::Instant::now();
        let read = drain(stalled, rx, REFUSED).await;
        assert_eq!(read, 3);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the idle limit ended it"
        );
    }

    #[tokio::test]
    async fn draining_stops_at_the_time_limit_of_a_trickle() {
        // a byte every 20 ms never trips the idle limit, only the total one
        let trickle = stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some((Ok::<_, Infallible>(Bytes::from_static(b"x")), ()))
        });
        let (_tx, rx) = watch::channel(Some(budget(u64::MAX, 300, 200)));
        let started = std::time::Instant::now();
        let read = drain(Body::from_stream(trickle), rx, REFUSED).await;
        assert!(read > 1, "it kept reading while bytes came: {read}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the total limit ended it"
        );
    }

    #[tokio::test]
    async fn only_a_body_left_unfinished_is_drained() {
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        // holds `tx` until the stream itself is dropped, so `rx` tells when reading ended
        let held = stream::unfold(Some(tx), |tx| async move {
            let _keep = tx;
            std::future::pending::<Option<(Result<Bytes, Infallible>, _)>>().await
        });
        let (_verdict_tx, verdict_rx) = watch::channel(None);
        let unfinished = LingeringBody {
            inner: Some(Body::from_stream(held)),
            finished: false,
            undecided: budget(u64::MAX, 200, 200),
            verdict: verdict_rx.clone(),
        };
        drop(unfinished);
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
            "the task reading it holds the body after the drop"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), rx)
                .await
                .is_ok(),
            "the task ends at its limit"
        );

        let empty = LingeringBody {
            inner: Some(Body::empty()),
            finished: false,
            undecided: REFUSED,
            verdict: verdict_rx,
        };
        assert!(empty.is_end_stream());
        drop(empty);
    }
}
