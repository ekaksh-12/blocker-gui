use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::hosts::load_domains;
use crate::paths;

fn as_str(path: std::path::PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

/// Generate the local Root CA (once) and a SAN server certificate covering all blocked domains.
/// Silently does nothing when `openssl` is unavailable or the state directory is not writable.
pub fn ensure_certs() {
    let state_dir = paths::state_dir();
    if fs::create_dir_all(&state_dir).is_err() {
        return;
    }

    let ca_cert = as_str(paths::ca_cert_path());
    let ca_key = as_str(paths::ca_key_path());
    let server_cert = as_str(paths::server_cert_path());
    let server_key = as_str(paths::server_key_path());
    let san_conf = as_str(paths::san_conf_path());

    if !Path::new(&ca_cert).exists() || !Path::new(&ca_key).exists() {
        let _ = Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                "-keyout", &ca_key,
                "-out", &ca_cert,
                "-days", "3650",
                "-subj", "/CN=Blocker Local CA",
            ])
            .output();
    }

    let mut san = String::from(
        "[req]\n\
         distinguished_name = dn\n\
         req_extensions = v3_req\n\
         prompt = no\n\
         [dn]\n\
         CN = blocker.local\n\
         [v3_req]\n\
         subjectAltName = @alt_names\n\
         [alt_names]\n\
         DNS.1 = localhost\n\
         IP.1 = 127.0.0.1\n",
    );

    let mut idx = 2;
    for d in load_domains() {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            continue;
        }
        san.push_str(&format!("DNS.{} = {}\n", idx, trimmed));
        idx += 1;
        san.push_str(&format!("DNS.{} = www.{}\n", idx, trimmed));
        idx += 1;
    }

    if fs::write(&san_conf, &san).is_err() {
        return;
    }

    let csr_path = as_str(state_dir.join("server.csr"));
    let ok_req = Command::new("openssl")
        .args([
            "req", "-new", "-newkey", "rsa:2048", "-nodes",
            "-keyout", &server_key,
            "-out", &csr_path,
            "-config", &san_conf,
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if ok_req {
        let _ = Command::new("openssl")
            .args([
                "x509", "-req",
                "-in", &csr_path,
                "-CA", &ca_cert,
                "-CAkey", &ca_key,
                "-CAcreateserial",
                "-out", &server_cert,
                "-days", "365",
                "-extensions", "v3_req",
                "-extfile", &san_conf,
            ])
            .output();
        let _ = fs::remove_file(&csr_path);
    }
}

/// Start HTTP (port 80) and HTTPS (port 443) block-page servers in background threads.
pub fn start_block_servers() {
    std::thread::spawn(|| {
        if let Ok(listener) = TcpListener::bind("127.0.0.1:80") {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || handle_plain(stream));
            }
        }
    });

    if let Some(tls_config) = load_tls_config() {
        std::thread::spawn(move || {
            if let Ok(listener) = TcpListener::bind("127.0.0.1:443") {
                for stream in listener.incoming().flatten() {
                    let cfg = Arc::clone(&tls_config);
                    std::thread::spawn(move || handle_tls(stream, cfg));
                }
            }
        });
    }
}

fn load_tls_config() -> Option<Arc<ServerConfig>> {
    let cert_file = fs::File::open(paths::server_cert_path()).ok()?;
    let key_file = fs::File::open(paths::server_key_path()).ok()?;

    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .filter_map(Result::ok)
        .collect();
    if certs.is_empty() {
        return None;
    }

    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file)).ok()??;

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .ok()?;

    Some(Arc::new(config))
}

fn handle_plain(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    serve_http(&mut stream);
}

fn handle_tls(stream: TcpStream, config: Arc<ServerConfig>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(conn) = ServerConnection::new(config) else {
        return;
    };
    let mut tls = StreamOwned::new(conn, stream);
    serve_http(&mut tls);
}

fn serve_http<S: Read + Write>(stream: &mut S) {
    let mut buf = [0u8; 2048];
    let n = stream.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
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
