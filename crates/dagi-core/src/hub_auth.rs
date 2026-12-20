//! Authentication for the cockpit's loopback IPC hub.
//!
//! Binding to `127.0.0.1` keeps remote hosts out but not local callers. That includes any web
//! page the user opens: a no-CORS `fetch` POST to `http://127.0.0.1:<port>` delivers its body
//! as plain lines, and the hub reads newline-delimited JSON. Without this check a page could
//! inject fake "captured code" into the build loop.
//!
//! The cockpit generates a random token at startup and writes it to `.factory/hub.token` in the
//! workspace, which only the user can read. The native-messaging proxy, which Chrome starts with
//! the workspace path, reads it and sends `{"type":"HUB_AUTH","token":...}` as its first line.
//! The hub drops any connection whose first line is not exactly that. An HTTP request line
//! (`POST / HTTP/1.1`) is never valid JSON, so browser traffic is rejected before its body is read.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Raw token length in bytes (hex-encoded to twice this).
pub const TOKEN_BYTES: usize = 32;
/// The hub stops waiting for the auth line after this long.
pub const AUTH_TIMEOUT_MS: u64 = 5_000;
/// Longest first line the hub will consider before rejecting the connection.
pub const MAX_AUTH_LINE: usize = 512;

pub fn token_path(workspace: &Path) -> PathBuf {
    workspace.join(".factory").join("hub.token")
}

/// A fresh random token from the operating system's CSPRNG.
pub fn generate_token() -> Result<String, String> {
    let mut raw = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut raw).map_err(|e| format!("OS random source unavailable: {e}"))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// Generates a token and writes it to `.factory/hub.token`, replacing any earlier session's.
pub fn issue_token(workspace: &Path) -> Result<String, String> {
    let token = generate_token()?;
    let path = token_path(workspace);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    fs::write(&path, &token).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(token)
}

/// Reads the current session's token; `None` while the cockpit has not started yet.
pub fn read_token(workspace: &Path) -> Option<String> {
    let token = fs::read_to_string(token_path(workspace)).ok()?;
    let token = token.trim();
    is_well_formed(token).then(|| token.to_string())
}

fn is_well_formed(token: &str) -> bool {
    token.len() == TOKEN_BYTES * 2 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The line the proxy sends first (without the trailing newline).
pub fn auth_line(token: &str) -> String {
    json!({ "type": "HUB_AUTH", "token": token }).to_string()
}

/// True only when `line` is a `HUB_AUTH` frame carrying exactly `expected`.
pub fn verify_auth_line(line: &str, expected: &str) -> bool {
    if line.len() > MAX_AUTH_LINE || !is_well_formed(expected) {
        return false;
    }
    let Ok(frame) = serde_json::from_str::<Value>(line.trim()) else {
        return false;
    };
    if frame.get("type").and_then(Value::as_str) != Some("HUB_AUTH") {
        return false;
    }
    let Some(offered) = frame.get("token").and_then(Value::as_str) else {
        return false;
    };
    constant_time_eq(offered.as_bytes(), expected.as_bytes())
}

/// Compares without an early exit, so response timing does not reveal how many bytes matched.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("dagi-hub-auth-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn tokens_are_random_hex_of_fixed_length() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(is_well_formed(&a));
        assert_ne!(a, b);
    }

    #[test]
    fn issued_token_round_trips_through_the_workspace() {
        let w = ws("roundtrip");
        assert_eq!(read_token(&w), None, "no token before the cockpit starts");
        let t = issue_token(&w).unwrap();
        assert_eq!(read_token(&w).as_deref(), Some(t.as_str()));
        let t2 = issue_token(&w).unwrap();
        assert_ne!(t, t2, "each session replaces the previous token");
        assert_eq!(read_token(&w).as_deref(), Some(t2.as_str()));
    }

    #[test]
    fn malformed_token_files_are_ignored() {
        let w = ws("malformed");
        fs::create_dir_all(w.join(".factory")).unwrap();
        for bad in [
            "",
            "short",
            &"g".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            fs::write(token_path(&w), bad).unwrap();
            assert_eq!(read_token(&w), None, "{bad:?}");
        }
        fs::write(token_path(&w), format!("{}\n", "a".repeat(64))).unwrap();
        assert_eq!(
            read_token(&w),
            Some("a".repeat(64)),
            "trailing newline is tolerated"
        );
    }

    #[test]
    fn only_the_exact_auth_frame_is_accepted() {
        let t = "0123456789abcdef".repeat(4);
        assert!(verify_auth_line(&auth_line(&t), &t));
        assert!(verify_auth_line(&format!("  {}  ", auth_line(&t)), &t));
        let other = "f".repeat(64);
        assert!(!verify_auth_line(&auth_line(&other), &t), "wrong token");
        assert!(
            !verify_auth_line(&auth_line(&t[..63]), &t),
            "truncated token"
        );
        assert!(
            !verify_auth_line(&auth_line(&t), &t[..63]),
            "malformed expected token"
        );
        assert!(!verify_auth_line(
            &format!(r#"{{"type":"DISPATCH_PROMPT","token":"{t}"}}"#),
            &t
        ));
        assert!(
            !verify_auth_line(r#"{"type":"HUB_AUTH"}"#, &t),
            "missing token"
        );
        assert!(
            !verify_auth_line(r#"{"type":"HUB_AUTH","token":7}"#, &t),
            "non-string token"
        );
        assert!(
            !verify_auth_line("POST / HTTP/1.1", &t),
            "browser request line"
        );
        assert!(!verify_auth_line("", &t));
        let padded = format!(
            r#"{{"type":"HUB_AUTH","token":"{t}","pad":"{}"}}"#,
            "x".repeat(MAX_AUTH_LINE)
        );
        assert!(!verify_auth_line(&padded, &t), "oversized line");
        let at_cap = format!(r#"{{"type":"HUB_AUTH","token":"{t}","pad":""}}"#);
        let at_cap = format!("{at_cap}{}", " ".repeat(MAX_AUTH_LINE - at_cap.len()));
        assert_eq!(at_cap.len(), MAX_AUTH_LINE);
        assert!(
            verify_auth_line(&at_cap, &t),
            "a line of exactly the cap is accepted"
        );
    }

    #[test]
    fn constant_time_eq_matches_plain_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }
}
