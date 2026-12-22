//! How large the network frames of a request body get, as hyper hands them to the server
//! with the server's settings (HTTP/1.1 buffer setting of 64 KiB, HTTP/2 defaults). A
//! compressed body that arrives in one frame is held whole while it is decoded, so this
//! bounds that case (see `docs/storage.md`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test code fails loudly and prints what it measured"
)]

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;

/// Largest frame and frame count of each body the server got.
type Seen = Arc<Mutex<Vec<(usize, usize)>>>;

async fn serve(listener: tokio::net::TcpListener, seen: Seen) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let seen = Arc::clone(&seen);
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let seen = Arc::clone(&seen);
                async move {
                    let mut body = req.into_body();
                    let (mut max, mut n) = (0, 0);
                    while let Some(f) = body.frame().await {
                        if let Ok(d) = f.unwrap().into_data() {
                            max = max.max(d.len());
                            n += 1;
                        }
                    }
                    seen.lock().unwrap().push((max, n));
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::new())))
                }
            });
            let mut b = auto::Builder::new(TokioExecutor::new());
            // As the server sets it (server.rs, MAX_H1_BUFFER).
            b.http1().max_buf_size(64 * 1024);
            let _ = b.serve_connection(TokioIo::new(stream), svc).await;
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_frames_stay_small() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Seen = Arc::default();
    tokio::spawn(serve(listener, Arc::clone(&seen)));
    let body = Bytes::from(vec![7u8; 8 << 20]);
    for h2 in [false, true] {
        let mut b = hyper_util::client::legacy::Client::builder(TokioExecutor::new());
        b.http2_only(h2);
        let client: hyper_util::client::legacy::Client<_, Full<Bytes>> = b.build_http();
        let req = Request::post(format!("http://{addr}/"))
            .body(Full::new(body.clone()))
            .unwrap();
        let r = client.request(req).await.unwrap();
        assert!(r.status().is_success());
        let (max, n) = *seen.lock().unwrap().last().unwrap();
        println!("http2={h2}: 8 MiB body in {n} frames, largest {max} bytes");
        // HTTP/2: DATA frames of at most 16 KiB (the default the server keeps). HTTP/1.1:
        // what one socket read gave (measured 112 KiB at most on loopback); a loose bound.
        let cap = if h2 { 16 * 1024 } else { 1 << 20 };
        assert!(max <= cap, "largest frame {max} over {cap}");
        assert!(n >= 8, "{n} frames");
    }
}
