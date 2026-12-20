//! Recorded-response HTTP server for tests (`mock` feature): answers each request on
//! `127.0.0.1` with the next canned reply and records what it received, so adapter and cockpit
//! tests run end to end without a key or a network.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

/// One canned reply: HTTP status, extra headers, body.
pub type Reply = (u16, Vec<(&'static str, String)>, String);

/// Requests as received: the request line and headers, a blank line, then the body.
pub type Seen = Arc<Mutex<Vec<String>>>;

/// Serves `replies` in order, one per connection, and returns the base URL and the request log.
pub fn serve(replies: Vec<Reply>) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        for (reply, stream) in replies.into_iter().zip(listener.incoming()) {
            let Ok(mut stream) = stream else { return };
            let Ok(clone) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(clone);
            let mut head = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; len];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            if let Ok(mut l) = log.lock() {
                l.push(format!("{head}\n{}", String::from_utf8_lossy(&body)));
            }
            let (status, headers, text) = reply;
            let mut out = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                text.len()
            );
            for (k, v) in headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&text);
            if stream.write_all(out.as_bytes()).is_err() {
                return;
            }
        }
    });
    (format!("http://{addr}"), seen)
}

/// An OpenAI-compatible success body with `text` as the assistant message.
pub fn openai_reply(text: &str) -> String {
    serde_json::json!({
        "choices": [{ "message": { "role": "assistant", "content": text }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 2 }
    })
    .to_string()
}
