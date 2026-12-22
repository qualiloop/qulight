//! A stand-in model API for the snippet tests: answers `OpenAI` chat completions and
//! Anthropic messages requests with fixed, synthetic replies shaped like the real ones, so
//! SDK snippets run without an API key and without spending anything.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Synthetic `OpenAI` chat completion.
pub const OPENAI_REPLY: &str = r#"{"id":"chatcmpl-docs0001","object":"chat.completion","created":1765000000,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from a recorded reply.","refusal":null},"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":7,"total_tokens":19},"system_fingerprint":"fp_docs"}"#;

/// Synthetic Anthropic message.
pub const ANTHROPIC_REPLY: &str = r#"{"id":"msg_docs0001","type":"message","role":"assistant","model":"claude-haiku-5-5","content":[{"type":"text","text":"Hello from a recorded reply."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":7}}"#;

/// A running stand-in server. It stops with the process.
#[derive(Debug)]
pub struct FakeModel {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    /// Requests answered so far.
    pub served: Arc<AtomicUsize>,
}

fn answer(stream: &mut TcpStream, served: &AtomicUsize) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length.min(16 << 20)];
    reader.read_exact(&mut body)?;
    drop(body);
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let path = path.split('?').next().unwrap_or_default();
    let (status, reply) = if path.ends_with("/chat/completions") {
        ("200 OK", OPENAI_REPLY)
    } else if path.ends_with("/messages") {
        ("200 OK", ANTHROPIC_REPLY)
    } else {
        ("404 Not Found", r#"{"error":{"message":"not found"}}"#)
    };
    served.fetch_add(1, Ordering::Relaxed);
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nrequest-id: req_docs\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )?;
    stream.flush()
}

/// Starts the server on a free loopback port.
///
/// # Errors
///
/// When no port can be bound.
pub fn start() -> std::io::Result<FakeModel> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let served = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&served);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let count = Arc::clone(&count);
            std::thread::spawn(move || {
                let _ = answer(&mut stream, &count);
            });
        }
    });
    Ok(FakeModel { url, served })
}
