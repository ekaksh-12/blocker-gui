use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Maximum number of simultaneous focus-page connections. A blocked page is a
/// tiny static response, so a small fixed cap is plenty and keeps a malicious
/// local process from exhausting threads.
const MAX_CONNECTIONS: usize = 32;
/// Maximum request bytes we are willing to read before replying.
const REQUEST_LIMIT: u64 = 8192;
/// How often the server retries binding port 80 while a replacement watcher
/// takes ownership of the port from the previous session.
const BIND_RETRY: Duration = Duration::from_secs(2);
/// Absolute bound on reading one request. A client that trickles bytes cannot
/// hold a connection slot indefinitely.
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);

/// Certificate generation removed: Blocker no longer creates a local CA or
/// server certificates, so nothing needs to be trusted.
///
/// This server only answers plain HTTP on port 80. A hosts file changes name
/// resolution, not protocol or port, so an `https://` request still goes to
/// 127.0.0.1:443 and fails to connect instead of showing this page.
pub fn ensure_certs() {}

/// Start the HTTP block-page server in a background thread (uncontrolled).
pub fn start_block_servers() {
    start_block_servers_controlled(Arc::new(AtomicBool::new(false)), String::new());
}

/// Start the HTTP block-page server, bounded and observable.
///
/// * `stop` ends the accept loop (and is also set by the watcher on exit).
/// * `session` lets a replacement watcher take over port 80: when the session
///   changes, the old server stops and the new watcher retries binding instead
///   of silently serving nothing.
pub fn start_block_servers_controlled(stop: Arc<AtomicBool>, session: String) {
    std::thread::spawn(move || {
        let active = Arc::new(AtomicUsize::new(0));

        while !stop.load(Ordering::SeqCst) {
            if session_changed(&session) {
                break;
            }

            let listener = match TcpListener::bind("127.0.0.1:80") {
                Ok(listener) => listener,
                Err(error) => {
                    // Port 80 may still be owned by the previous watcher. This is
                    // a focus-page problem, not a hosts-restoration failure, so
                    // it is recorded separately and can never hide a real
                    // recovery error.
                    crate::blocker::record_focus_page_warning(&format!(
                        "The focus page could not bind 127.0.0.1:80 ({error}); retrying."
                    ));
                    sleep_unless_stopped(&stop, BIND_RETRY);
                    continue;
                }
            };

            crate::blocker::clear_focus_page_warning();
            let _ = listener.set_nonblocking(true);
            loop {
                if stop.load(Ordering::SeqCst) || session_changed(&session) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                            let mut stream = stream;
                            respond_busy(&mut stream);
                            continue;
                        }
                        let counter = active.clone();
                        counter.fetch_add(1, Ordering::SeqCst);
                        std::thread::spawn(move || {
                            let _guard = ActiveGuard(counter);
                            handle_plain(stream);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Err(_) => break,
                }
            }
        }
    });
}

fn session_changed(session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    crate::blocker::current_session_id().as_deref() != Some(session)
}

fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) {
    let deadline = std::time::Instant::now() + duration;
    while std::time::Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn respond_busy(stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let body = "Too many blocked-page requests. Close a tab and try again.";
    let response = format!(
        "HTTP/1.1 503 Service Unavailable\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
}

fn handle_plain(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    serve_http(&mut stream);
}

fn serve_http<S: Read + Write>(stream: &mut S) {
    let buf = read_headers(stream);
    let req = String::from_utf8_lossy(&buf);
    let host = req
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("host:") {
                Some(line[5..].trim().split(':').next().unwrap_or("").to_string())
            } else {
                None
            }
        })
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "This site".to_string());

    let remaining = remaining_seconds();
    let body = build_block_page(remaining, &host);
    let response = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store, no-cache, must-revalidate\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Read until the end of the HTTP headers, the size limit, or the absolute
/// deadline.
///
/// Browsers keep the connection open while they wait for the response, so
/// reading to end-of-stream blocked every request until the socket timeout.
fn read_headers<S: Read>(stream: &mut S) -> Vec<u8> {
    let started = Instant::now();
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];

    while buf.len() < REQUEST_LIMIT as usize {
        if started.elapsed() >= REQUEST_DEADLINE {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buf.extend_from_slice(&chunk[..read]);
                if header_complete(&buf) {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    buf
}

fn header_complete(buf: &[u8]) -> bool {
    buf.windows(4).any(|window| window == b"\r\n\r\n")
        || buf.windows(2).any(|window| window == b"\n\n")
}

fn remaining_seconds() -> u64 {
    crate::blocker::remaining_seconds().unwrap_or(0)
}

fn build_block_page(remaining: u64, host: &str) -> String {
    let safe_host = host
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Site Blocked — Focus Mode</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  body {{
    font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
    background: #0f1117;
    color: #e6edf3;
    min-height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
  }}
  .card {{
    background: #161b22;
    border: 1px solid #30363d;
    border-radius: 16px;
    padding: 40px 48px;
    max-width: 480px;
    width: 100%;
    text-align: center;
    box-shadow: 0 20px 50px rgba(0,0,0,0.45);
  }}
  .badge {{
    display: inline-block;
    background: rgba(248, 81, 73, 0.15);
    color: #ff7b72;
    border: 1px solid rgba(248, 81, 73, 0.35);
    padding: 4px 12px;
    border-radius: 999px;
    font-size: 13px;
    font-weight: 600;
    margin-bottom: 18px;
  }}
  h1 {{ font-size: 26px; margin-bottom: 8px; }}
  .host {{ color: #8b949e; font-size: 15px; margin-bottom: 28px; word-break: break-all; }}
  .timer {{
    font-size: 52px;
    font-weight: 700;
    font-variant-numeric: tabular-nums;
    letter-spacing: 2px;
    color: #58a6ff;
    margin-bottom: 10px;
  }}
  .label {{ color: #8b949e; font-size: 14px; }}
</style>
</head>
<body>
  <div class="card">
    <div class="badge">FOCUS MODE ACTIVE</div>
    <h1>Stay Focused</h1>
    <p class="host">{safe_host} is currently blocked</p>
    <div class="timer" id="timer">--:--</div>
    <p class="label">Time remaining until unlock</p>
  </div>
<script>
  let rem = {remaining};
  const el = document.getElementById('timer');
  function fmt(s) {{
    if (s <= 0) return '00:00';
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const sec = s % 60;
    const pad = n => String(n).padStart(2, '0');
    return h > 0 ? `${{pad(h)}}:${{pad(m)}}:${{pad(sec)}}` : `${{pad(m)}}:${{pad(sec)}}`;
  }}
  function tick() {{
    el.textContent = fmt(rem);
    if (rem <= 0) {{
      setTimeout(() => location.reload(), 2000);
      return;
    }}
    rem--;
    setTimeout(tick, 1000);
  }}
  tick();
</script>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the whole request on the first read, then fails the test if the
    /// server asks for more: that proves the reader stopped at the header
    /// terminator instead of waiting for the connection to close.
    struct RequestStream {
        payload: Vec<u8>,
        sent: bool,
        output: Vec<u8>,
    }

    impl Read for RequestStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                !self.sent,
                "serve_http read past the HTTP header terminator"
            );
            self.sent = true;
            let len = self.payload.len().min(buf.len());
            buf[..len].copy_from_slice(&self.payload[..len]);
            Ok(len)
        }
    }

    impl Write for RequestStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_request_is_answered_as_soon_as_its_headers_arrive() {
        let mut stream = RequestStream {
            payload: b"GET / HTTP/1.1\r\nHost: youtube.com\r\n\r\nbody-that-must-not-be-read"
                .to_vec(),
            sent: false,
            output: Vec::new(),
        };
        let started = Instant::now();
        serve_http(&mut stream);

        let response = String::from_utf8_lossy(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("youtube.com"));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the response must not wait for the socket timeout"
        );
    }

    #[test]
    fn header_terminator_detection_handles_both_line_endings() {
        assert!(header_complete(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n"));
        assert!(header_complete(b"GET / HTTP/1.0\nHost: a\n\n"));
        assert!(!header_complete(b"GET / HTTP/1.1\r\nHost: a\r\n"));
    }

    #[test]
    fn html_escapes_host() {
        let page = build_block_page(10, "<script>alert(1)</script>");
        assert!(!page.contains("<script>alert(1)</script>"));
        assert!(page.contains("&lt;script&gt;"));
    }

    #[test]
    fn page_contains_countdown() {
        let page = build_block_page(123, "example.com");
        assert!(page.contains("let rem = 123;"));
    }
}
