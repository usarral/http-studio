//! Tests for the redirect policy, against a real socket.
//!
//! The policy is settled when `reqwest`'s client is built, so the only thing
//! worth checking is what crosses the wire: a double of the transport would
//! assert that a flag was read, not that the redirect was left alone.

// In tests, `unwrap`/`expect` document the expectation and their panic IS the failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use futures_util::StreamExt;
use http_studio_application::HttpTransport;
use http_studio_domain::{
    Body, Exchange, ExecutionEvent, HttpMethod, RequestId, RequestOptions, ResolvedRequest,
};
use http_studio_infrastructure::ReqwestTransport;

/// A server where `/start` redirects to `/end`, alive while the test runs.
fn redirecting_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request_line = lines.next().unwrap().unwrap();
            // The request is read whole before answering: closing with bytes
            // still unread resets the connection under the client.
            while !lines.next().unwrap().unwrap().is_empty() {}

            let response = if request_line.contains(" /start ") {
                "HTTP/1.1 302 Found\r\nLocation: /end\r\nSet-Cookie: session=1\r\n"
            } else {
                "HTTP/1.1 200 OK\r\n"
            };
            write!(
                stream,
                "{response}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });

    address
}

/// Sends `GET /start` with the given options and returns the exchange.
async fn get_start(options: RequestOptions) -> Exchange {
    let transport = ReqwestTransport::new(Duration::from_secs(5)).unwrap();
    let request = ResolvedRequest {
        id: RequestId::new("demo/start"),
        method: HttpMethod::Get,
        url: format!("http://{}/start", redirecting_server())
            .parse()
            .unwrap(),
        headers: Vec::new(),
        body: Body::Empty,
        options,
    };

    match transport.execute(request).collect::<Vec<_>>().await.pop() {
        Some(ExecutionEvent::Completed { exchange }) => *exchange,
        other => panic!("the execution did not complete: {other:?}"),
    }
}

#[tokio::test]
async fn a_redirect_is_followed_by_default() {
    assert_eq!(get_start(RequestOptions::default()).await.head.status, 200);
}

#[tokio::test]
async fn a_request_that_stops_at_the_redirect_gets_its_headers() {
    // Both TLS policies have their own pair of clients, and forgetting the
    // redirect in one of them would only show up against that one.
    for insecure_tls in [false, true] {
        let head = get_start(RequestOptions {
            insecure_tls,
            no_redirect: true,
        })
        .await
        .head;

        assert_eq!(head.status, 302, "insecure_tls: {insecure_tls}");
        for name in ["location", "set-cookie"] {
            assert!(
                head.headers.iter().any(|header| header.name == name),
                "the redirect's `{name}` is what the directive is for"
            );
        }
    }
}
