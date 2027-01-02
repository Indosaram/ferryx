//! One authenticated daemon connection carries the original owner's HTTP gateway.
use axum::response::IntoResponse;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub struct Connection<S> {
    pub stream: S,
    pub closed: tokio::sync::watch::Sender<bool>,
    pub read_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    pub write_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}
fn progress<T>(
    result: Poll<io::Result<T>>,
    timer: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<T>> {
    use std::future::Future;
    match result {
        Poll::Ready(result) => {
            *timer = None;
            Poll::Ready(result)
        }
        Poll::Pending => {
            let deadline = timer.get_or_insert_with(|| {
                Box::pin(tokio::time::sleep(std::time::Duration::from_secs(10)))
            });
            match deadline.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "machine gateway I/O deadline",
                ))),
                Poll::Pending => Poll::Pending,
            }
        }
    }
}
impl<S> Drop for Connection<S> {
    fn drop(&mut self) {
        self.closed.send_replace(true);
    }
}
impl<S: AsyncRead + Unpin> AsyncRead for Connection<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        progress(result, &mut self.read_deadline, cx)
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, bytes);
        progress(result, &mut self.write_deadline, cx)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        progress(result, &mut self.write_deadline, cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_shutdown(cx);
        progress(result, &mut self.write_deadline, cx)
    }
}
pub struct Listener<S> {
    pub connection: Option<Connection<S>>,
}
impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> axum::serve::Listener for Listener<S> {
    type Io = Connection<S>;
    type Addr = ();
    async fn accept(&mut self) -> (Self::Io, ()) {
        match self.connection.take() {
            Some(stream) => (stream, ()),
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Holds the guard `admit` returns for exactly as long as one HTTP request is being served; a
/// refused admission answers 503 with the refusal code. `admit` is told the method and path.
pub fn guard_each_request<G, F>(router: axum::Router, admit: F) -> axum::Router
where
    G: Send + 'static,
    F: Fn(String) -> Result<Option<G>, String> + Clone + Send + Sync + 'static,
{
    router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let admit = admit.clone();
            async move {
                if is_document_poll(&request) {
                    return next.run(request).await;
                }
                let what = format!("{} {}", request.method(), request.uri().path());
                let _guard = match admit(what) {
                    Ok(guard) => guard,
                    Err(error) => {
                        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, error)
                            .into_response();
                    }
                };
                next.run(request).await
            }
        },
    ))
}

/// Whether the request is a GET long poll waiting up to 25 s for a newer document: a handover
/// must not wait for that (matching `LayoutGet`), while writes on the same paths stay guarded.
fn is_document_poll(request: &axum::extract::Request) -> bool {
    if request.method() != axum::http::Method::GET {
        return false;
    }
    matches!(
        request.uri().path(),
        "/api/v1/workspace/layout" | "/api/v1/workspace/view"
    ) && request.uri().query().is_some_and(|query| {
        query
            .split('&')
            .any(|pair| pair.starts_with("afterRevision="))
    })
}

pub(super) async fn serve<S>(stream: S, state: Arc<crate::remote::state::RemoteGatewayState>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // The gateway connection is long-lived (a peer keeps it open for websocket streams and
    // reuses it), so it must not hold a RetirementGuard: a handover commit waits for every
    // guarded request to finish, and an open gateway would block it for good (HANDOVER_BUSY).
    // Each HTTP request holds the guard only while it is being served, like the one-shot
    // requests on the daemon socket.
    let sessions = state
        .machine_services
        .as_ref()
        .map(|services| Arc::clone(&services.sessions));
    if let Some(sessions) = &sessions {
        if let Err(error) = crate::daemon::session_service::daemon_sessions(sessions.as_ref())
            .retain_machine_request("gateway connection")
        {
            tracing::warn!(%error, "Retiring machine gateway rejected connection");
            return;
        }
    }
    let (closed, mut receiver) = tokio::sync::watch::channel(false);
    let listener = Listener {
        connection: Some(Connection {
            stream,
            closed,
            read_deadline: None,
            write_deadline: None,
        }),
    };
    let router = guard_each_request(
        crate::remote::server::create_remote_router(state),
        move |what| {
            sessions
                .as_ref()
                .map(|sessions| {
                    crate::daemon::session_service::daemon_sessions(sessions.as_ref())
                        .retain_machine_request(what)
                })
                .transpose()
                .map(Option::flatten)
        },
    );
    if let Err(error) = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            drop(receiver.wait_for(|closed| *closed).await);
        })
        .await
    {
        tracing::warn!(%error, "Legacy machine gateway connection failed");
    }
}
