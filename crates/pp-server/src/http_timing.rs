use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, connect_info::Connected},
    http::{HeaderValue, Version},
    middleware::Next,
    response::Response,
    serve::{IncomingStream, Listener},
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Instant,
};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

#[derive(Clone, Debug)]
struct Connection {
    id: u64,
    accepted: Instant,
    requests: Arc<AtomicU64>,
}

struct ApiListener {
    listener: TcpListener,
    next_id: u64,
}

impl Listener for ApiListener {
    type Io = TcpStream;
    type Addr = Connection;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, _) = Listener::accept(&mut self.listener).await;
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not set TCP_NODELAY on API connection");
        }
        self.next_id += 1;
        (
            stream,
            Connection {
                id: self.next_id,
                accepted: Instant::now(),
                requests: Arc::default(),
            },
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()?;
        Ok(Connection {
            id: 0,
            accepted: Instant::now(),
            requests: Arc::default(),
        })
    }
}

impl Connected<IncomingStream<'_, ApiListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, ApiListener>) -> Self {
        stream.remote_addr().clone()
    }
}

/// Serves the loopback API used directly or behind a TLS proxy.
pub async fn serve_api(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    axum::serve(
        ApiListener {
            listener,
            next_id: 0,
        },
        router.into_make_service_with_connect_info::<Connection>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

#[derive(Clone, Copy)]
pub(crate) struct RequestTiming(Instant);

impl RequestTiming {
    pub(crate) fn response(
        self,
        id: Uuid,
        operation: &'static str,
        handler: Instant,
        serialize: Instant,
        mut response: Response,
    ) -> Response {
        let ready = Instant::now();
        response.extensions_mut().insert(ResponseTiming {
            id,
            operation,
            ready,
            request_decode_us: micros(handler.duration_since(self.0)),
            serialize_us: micros(ready.duration_since(serialize)),
        });
        response
    }
}

#[derive(Clone, Copy)]
struct ResponseTiming {
    id: Uuid,
    operation: &'static str,
    ready: Instant,
    request_decode_us: u64,
    serialize_us: u64,
}

pub(crate) async fn measure(mut request: Request, next: Next) -> Response {
    let started = Instant::now();
    let version = request.version();
    let connection = request
        .extensions()
        .get::<ConnectInfo<Connection>>()
        .map(|info| {
            (
                info.0.id,
                info.0.requests.fetch_add(1, Ordering::Relaxed) + 1,
                micros(started.duration_since(info.0.accepted)),
            )
        });
    request.extensions_mut().insert(RequestTiming(started));
    let mut response = next.run(request).await;
    if let Some(timing) = response.extensions_mut().remove::<ResponseTiming>() {
        let total = timing.ready.duration_since(started);
        let connection_id = connection.map(|(id, _, _)| id);
        let request_number = connection.map(|(_, number, _)| number);
        let connection_age_us = connection.map(|(_, _, age)| age);
        tracing::debug!(
            target: "pp_http",
            sandbox = %timing.id,
            operation = timing.operation,
            protocol = ?version,
            ?connection_id,
            ?request_number,
            ?connection_age_us,
            status = response.status().as_u16(),
            request_decode_us = timing.request_decode_us,
            serialize_us = timing.serialize_us,
            response_ready_us = micros(total),
            "API response ready"
        );
        if let Ok(value) =
            HeaderValue::from_str(&format!("runtime;dur={:.3}", total.as_secs_f64() * 1000.0))
        {
            response.headers_mut().append("server-timing", value);
        }
        response.headers_mut().insert(
            "x-paperplanes-sandbox-id",
            HeaderValue::from_str(&timing.id.to_string()).expect("UUID is a valid header value"),
        );
        if !tracing::enabled!(target: "pp_http", tracing::Level::DEBUG) {
            return response;
        }
        let (parts, body) = response.into_parts();
        return Response::from_parts(
            parts,
            Body::new(TimedBody {
                timing,
                body,
                version,
            }),
        );
    }
    response
}

struct TimedBody {
    timing: ResponseTiming,
    body: Body,
    version: Version,
}

impl HttpBody for TimedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &result
            && let Some(data) = frame.data_ref()
        {
            tracing::debug!(
                target: "pp_http",
                sandbox = %self.timing.id,
                operation = self.timing.operation,
                protocol = ?self.version,
                bytes = data.len(),
                response_body_us = micros(self.timing.ready.elapsed()),
                end = self.body.is_end_stream(),
                "API body frame handed to HTTP transport"
            );
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

fn micros(duration: std::time::Duration) -> u64 {
    duration.as_micros() as u64
}
