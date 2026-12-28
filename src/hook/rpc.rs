use serde::Deserialize;
use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_RPC_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvResponse {
    #[serde(default)]
    metadata: ConvMetadata,
    #[serde(default)]
    annotations: ConvAnnotations,
    #[serde(default)]
    state: ConvState,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvMetadata {
    #[serde(default)]
    parent_conversation_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvAnnotations {
    #[serde(default)]
    title: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvState {
    #[serde(default)]
    summary: String,
}

fn parse_loopback_socket_addr(addr: &str) -> Option<(SocketAddr, String)> {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '@'))
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_part) = rest.split_once("]:")?;
        if host != "::1" {
            return None;
        }
        let port: u16 = port_part.parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some((
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            format!("[::1]:{}", port),
        ));
    }
    let (host, port_part) = trimmed.rsplit_once(':')?;
    let port: u16 = port_part.parse().ok()?;
    if port == 0 {
        return None;
    }
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        let host_hdr = format!("{}:{}", host, port);
        Some((
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            host_hdr,
        ))
    } else {
        None
    }
}

fn decode_chunked_body(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = raw[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[pos..pos + line_end]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        pos += line_end + 2;
        if chunk_len == 0 {
            return Some(out);
        }
        let end = pos.checked_add(chunk_len)?;
        if end + 2 > raw.len() || &raw[end..end + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&raw[pos..end]);
        pos = end + 2;
    }
}

fn post_loopback_json(
    addr: &str,
    path: &str,
    csrf: &str,
    body: &str,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let (sock_addr, host_header) = parse_loopback_socket_addr(addr)?;
    if !path.starts_with('/')
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
        || csrf.chars().any(|c| c == '\r' || c == '\n' || c.is_control())
    {
        return None;
    }
    let mut stream = TcpStream::connect_timeout(&sock_addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json\r\n\
         Connect-Protocol-Version: 1\r\n\
         x-antigravity-csrf-token: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        path,
        host_header,
        csrf,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut resp = Vec::new();
    stream
        .take(MAX_RPC_RESPONSE_BYTES as u64)
        .read_to_end(&mut resp)
        .ok()?;

    let split = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = std::str::from_utf8(&resp[..split]).ok()?;
    let body_bytes = &resp[split + 4..];

    let status_line = headers.lines().next()?;
    if !(status_line.starts_with("HTTP/1.1 200") || status_line.starts_with("HTTP/1.0 200")) {
        return None;
    }

    let is_chunked = headers.lines().any(|line| {
        let low = line.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    if is_chunked {
        decode_chunked_body(body_bytes)
    } else {
        Some(body_bytes.to_vec())
    }
}

pub(super) struct TimedCommandOutput {
    pub(super) success: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) stdout: Vec<u8>,
    pub(super) timed_out: bool,
}

pub(super) fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> io::Result<TimedCommandOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let fd = stdout_pipe.as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(4096);
    let mut timed_out = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        let slice_ms = remaining
            .as_millis()
            .min(150)
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            timed_out = true;
            break;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let take = (n as usize).min(max_stdout_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= max_stdout_bytes {
                timed_out = true;
                break;
            }
        } else {
            break;
        }
    }

    drop(stdout_pipe);
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(TimedCommandOutput {
            success: false,
            exit_code: None,
            stdout: buf,
            timed_out: true,
        });
    }
    let status = child.wait()?;
    Ok(TimedCommandOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout: buf,
        timed_out: false,
    })
}

pub(super) fn resolve_conversation_title_rpc(
    conversation_id: &str,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> Result<Option<String>, ()> {
    let addr = ls_address
        .map(String::from)
        .or_else(|| std::env::var("ANTIGRAVITY_LS_ADDRESS").ok())
        .unwrap_or_default();
    let csrf = csrf_token
        .map(String::from)
        .or_else(|| std::env::var("ANTIGRAVITY_CSRF_TOKEN").ok())
        .unwrap_or_default();
    if addr.is_empty() || csrf.is_empty() {
        return Ok(None);
    }

    let body = serde_json::json!({ "conversationId": conversation_id }).to_string();
    let Some(resp_body) = post_loopback_json(
        &addr,
        "/product.v1.ConversationService/GetConversation",
        &csrf,
        &body,
        Duration::from_secs(2),
    ) else {
        return Ok(None);
    };
    let Ok(conv) = serde_json::from_slice::<ConvResponse>(&resp_body) else {
        return Ok(None);
    };

    if !conv.metadata.parent_conversation_id.is_empty() {
        return Err(());
    }

    let title = if !conv.annotations.title.trim().is_empty() {
        Some(conv.annotations.title.trim().to_string())
    } else if !conv.state.summary.trim().is_empty() {
        Some(conv.state.summary.trim().chars().take(60).collect())
    } else {
        None
    };
    Ok(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_rpc_accepts_content_length_and_chunked_and_rejects_remote() {
        use std::net::TcpListener;

        assert!(parse_loopback_socket_addr("127.0.0.1:55408").is_some());
        assert!(parse_loopback_socket_addr("localhost:55408").is_some());
        assert!(parse_loopback_socket_addr("[::1]:55408").is_some());
        assert!(parse_loopback_socket_addr("example.com:80").is_none());
        assert!(parse_loopback_socket_addr("192.168.1.1:8080").is_none());
        assert!(parse_loopback_socket_addr("127.0.0.1:80/evil").is_none());
        assert!(parse_loopback_socket_addr("127.0.0.1:0").is_none());

        assert!(post_loopback_json(
            "127.0.0.1:55408",
            "/test",
            "bad\r\nheader",
            "{}",
            Duration::from_millis(100)
        )
        .is_none());

        // 1) Content-Length response + verify CSRF header sent in HTTP request
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = s.read(&mut req_buf).unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]).to_string();
            assert!(req.contains("x-antigravity-csrf-token: secret-tok-123"));
            let body = r#"{"annotations":{"title":"Loopback OK"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let got = post_loopback_json(
            &addr,
            "/product.v1.ConversationService/GetConversation",
            "secret-tok-123",
            "{}",
            Duration::from_secs(2),
        )
        .expect("content-length response");
        server.join().unwrap();
        let conv: ConvResponse = serde_json::from_slice(&got).unwrap();
        assert_eq!(conv.annotations.title, "Loopback OK");

        // 2) Transfer-Encoding: chunked response
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap().to_string();
        let server2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = s.read(&mut req_buf);
            let p1 = br#"{"annotations":{"#;
            let p2 = br#""title":"Chunked OK"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                p1.len(),
                std::str::from_utf8(p1).unwrap(),
                p2.len(),
                std::str::from_utf8(p2).unwrap()
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let got2 = post_loopback_json(
            &addr2,
            "/product.v1.ConversationService/GetConversation",
            "tok",
            "{}",
            Duration::from_secs(2),
        )
        .expect("chunked response");
        server2.join().unwrap();
        let conv2: ConvResponse = serde_json::from_slice(&got2).unwrap();
        assert_eq!(conv2.annotations.title, "Chunked OK");
    }

    #[test]
    fn run_command_with_timeout_enforces_deadline_and_captures_stdout() {
        let mut fast = Command::new("/bin/sh");
        fast.args(["-c", "printf '{\"ok\":true}'"]);
        let out = run_command_with_timeout(&mut fast, Duration::from_secs(2), 4096).unwrap();
        assert!(out.success);
        assert!(!out.timed_out);
        assert_eq!(out.stdout, b"{\"ok\":true}");

        let started = Instant::now();
        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 5"]);
        let out2 = run_command_with_timeout(&mut slow, Duration::from_millis(150), 4096).unwrap();
        assert!(!out2.success);
        assert!(out2.timed_out);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

}
