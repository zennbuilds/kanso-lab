use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

const QGA_SENTINEL: u8 = 0xFF;
const FILE_CHUNK_RAW_BYTES: usize = 48 * 1024;

#[derive(Debug, Clone)]
pub struct QgaExecOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub signal: Option<i32>,
}

/// Minimal RFC 4648 base64 encoder (zero extra crate dependencies).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

/// Minimal RFC 4648 base64 decoder (ignores ASCII whitespace).
pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut saw_pad = false;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            bail!("invalid base64 data after padding");
        }
        let val: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("invalid base64 byte: 0x{b:02x}"),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn next_sync_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    let pid = std::process::id() as u64;
    ((pid.wrapping_mul(1_000_003) ^ nanos) & 0x7FFF_FFFF).max(1)
}

struct QgaSession {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl QgaSession {
    fn connect(port: u16, io_timeout: Duration) -> Result<Self> {
        if port == 0 {
            bail!("invalid QGA port 0");
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let connect_timeout = io_timeout.min(Duration::from_secs(3));
        let stream = TcpStream::connect_timeout(&addr, connect_timeout)
            .with_context(|| format!("failed to connect to QEMU Guest Agent at {addr}"))?;
        stream.set_read_timeout(Some(io_timeout))?;
        stream.set_write_timeout(Some(io_timeout))?;
        let reader = BufReader::new(stream.try_clone()?);
        let mut sess = Self { stream, reader };
        sess.sync_delimited()?;
        Ok(sess)
    }

    /// Synchronize the virtio-serial stream using `guest-sync-delimited` with `0xFF` sentinel
    /// so stale/partial output from prior connections never corrupts subsequent replies.
    fn sync_delimited(&mut self) -> Result<()> {
        let sync_id = next_sync_id();
        let req = format!(
            "{{\"execute\":\"guest-sync-delimited\",\"arguments\":{{\"id\":{sync_id}}}}}\n"
        );
        let mut frame = Vec::with_capacity(1 + req.len());
        frame.push(QGA_SENTINEL);
        frame.extend_from_slice(req.as_bytes());
        self.stream.write_all(&frame)?;
        self.stream.flush()?;

        // Read lines until we find a line containing the sentinel followed by our matching sync ID.
        let mut raw = Vec::new();
        for _ in 0..32 {
            raw.clear();
            let n = self.reader.read_until(b'\n', &mut raw)?;
            if n == 0 {
                bail!("QGA connection closed during guest-sync-delimited");
            }
            let slice = if let Some(pos) = raw.iter().rposition(|&b| b == QGA_SENTINEL) {
                &raw[pos + 1..]
            } else {
                &raw[..]
            };
            if let Ok(val) = serde_json::from_slice::<Value>(slice) {
                if val.get("return").and_then(Value::as_u64) == Some(sync_id) {
                    return Ok(());
                }
            }
        }
        bail!("QGA failed to acknowledge guest-sync-delimited")
    }

    fn call(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let payload = match arguments {
            Some(args) => json!({ "execute": command, "arguments": args }),
            None => json!({ "execute": command }),
        };
        let mut line = serde_json::to_string(&payload)?;
        line.push('\n');
        self.stream.write_all(line.as_bytes())?;
        self.stream.flush()?;

        let mut resp_bytes = Vec::new();
        let n = self.reader.read_until(b'\n', &mut resp_bytes)?;
        if n == 0 {
            bail!("QGA connection closed while awaiting reply to `{command}`");
        }
        let cleaned = if let Some(pos) = resp_bytes.iter().rposition(|&b| b == QGA_SENTINEL) {
            &resp_bytes[pos + 1..]
        } else {
            &resp_bytes[..]
        };
        let val: Value = serde_json::from_slice(cleaned).with_context(|| {
            format!(
                "invalid JSON from QGA for `{command}`: {:?}",
                String::from_utf8_lossy(cleaned)
            )
        })?;
        if let Some(err) = val.get("error") {
            let desc = err
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("unknown QGA error");
            let class = err.get("class").and_then(Value::as_str).unwrap_or("Error");
            bail!("QGA `{command}` failed ({class}): {desc}");
        }
        Ok(val.get("return").cloned().unwrap_or(Value::Null))
    }
}

/// Fast health check for `qemu-guest-agent` readiness inside a VM.
pub fn ping(port: u16) -> bool {
    let Ok(mut sess) = QgaSession::connect(port, Duration::from_millis(1200)) else {
        return false;
    };
    sess.call("guest-ping", None).is_ok()
}

/// Request clean guest poweroff or reboot via QGA.
pub fn shutdown(port: u16, mode: &str) -> Result<()> {
    let mut sess = QgaSession::connect(port, Duration::from_secs(5))?;
    let _ = sess.call("guest-shutdown", Some(json!({ "mode": mode })));
    Ok(())
}

/// Spawn a command inside the guest via `guest-exec` and wait until it exits (or timeout).
pub fn exec(
    port: u16,
    path: &str,
    args: &[&str],
    env: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<QgaExecOutput> {
    let mut sess = QgaSession::connect(port, Duration::from_secs(10))?;
    let mut exec_args = json!({
        "path": path,
        "arg": args,
        "capture-output": true,
    });
    if !env.is_empty() {
        exec_args["env"] = json!(env);
    }
    if let Some(data) = input {
        exec_args["input-data"] = json!(base64_encode(data));
    }

    let ret = sess.call("guest-exec", Some(exec_args))?;
    let pid = ret
        .get("pid")
        .and_then(Value::as_i64)
        .context("QGA guest-exec did not return a pid")?;

    let deadline = Instant::now() + timeout;
    let mut poll_ms = 25u64;
    loop {
        let status = sess.call("guest-exec-status", Some(json!({ "pid": pid })))?;
        if status
            .get("exited")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let exit_code = status.get("exitcode").and_then(Value::as_i64).unwrap_or(-1) as i32;
            let signal = status
                .get("signal")
                .and_then(Value::as_i64)
                .map(|s| s as i32);
            let stdout = match status.get("out-data").and_then(Value::as_str) {
                Some(b64) => base64_decode(b64).unwrap_or_default(),
                None => Vec::new(),
            };
            let stderr = match status.get("err-data").and_then(Value::as_str) {
                Some(b64) => base64_decode(b64).unwrap_or_default(),
                None => Vec::new(),
            };
            return Ok(QgaExecOutput {
                exit_code,
                stdout,
                stderr,
                signal,
            });
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {}s waiting for guest command `{path}` (pid {pid})",
                timeout.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(poll_ms));
        poll_ms = (poll_ms + 25).min(150);
    }
}

/// Spawn a detached background command via `guest-exec` (does not wait for completion).
pub fn exec_detached(port: u16, path: &str, args: &[&str], env: &[&str]) -> Result<i64> {
    let mut sess = QgaSession::connect(port, Duration::from_secs(10))?;
    let mut exec_args = json!({
        "path": path,
        "arg": args,
        "capture-output": false,
    });
    if !env.is_empty() {
        exec_args["env"] = json!(env);
    }
    let ret = sess.call("guest-exec", Some(exec_args))?;
    ret.get("pid")
        .and_then(Value::as_i64)
        .context("QGA guest-exec did not return a pid")
}

/// Write arbitrary bytes to a guest file path via chunked `guest-file-write`.
pub fn write_file(port: u16, guest_path: &str, data: &[u8]) -> Result<()> {
    let mut sess = QgaSession::connect(port, Duration::from_secs(15))?;
    let handle = sess
        .call(
            "guest-file-open",
            Some(json!({ "path": guest_path, "mode": "wb" })),
        )?
        .as_i64()
        .context("QGA guest-file-open did not return an integer handle")?;

    let write_res = (|| -> Result<()> {
        for chunk in data.chunks(FILE_CHUNK_RAW_BYTES) {
            let b64 = base64_encode(chunk);
            sess.call(
                "guest-file-write",
                Some(json!({ "handle": handle, "buf-b64": b64 })),
            )?;
        }
        Ok(())
    })();

    let close_res = sess.call("guest-file-close", Some(json!({ "handle": handle })));
    write_res?;
    close_res?;
    Ok(())
}

/// Read arbitrary bytes from a guest file path via chunked `guest-file-read`.
pub fn read_file(port: u16, guest_path: &str) -> Result<Vec<u8>> {
    let mut sess = QgaSession::connect(port, Duration::from_secs(15))?;
    let handle = sess
        .call(
            "guest-file-open",
            Some(json!({ "path": guest_path, "mode": "rb" })),
        )?
        .as_i64()
        .context("QGA guest-file-open did not return an integer handle")?;

    let mut out = Vec::new();
    let read_res = (|| -> Result<()> {
        loop {
            let resp = sess.call(
                "guest-file-read",
                Some(json!({ "handle": handle, "count": FILE_CHUNK_RAW_BYTES })),
            )?;
            if let Some(b64) = resp.get("buf-b64").and_then(Value::as_str) {
                if !b64.is_empty() {
                    out.extend_from_slice(&base64_decode(b64)?);
                }
            }
            if resp.get("eof").and_then(Value::as_bool).unwrap_or(true) {
                break;
            }
        }
        Ok(())
    })();

    let close_res = sess.call("guest-file-close", Some(json!({ "handle": handle })));
    read_res?;
    close_res?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn base64_roundtrips_all_padding_cases() {
        for sample in [
            &b""[..],
            &b"f"[..],
            &b"fo"[..],
            &b"foo"[..],
            &b"foob"[..],
            &b"fooba"[..],
            &b"foobar"[..],
            &[0u8, 1, 2, 253, 254, 255],
        ] {
            let enc = base64_encode(sample);
            let dec = base64_decode(&enc).unwrap();
            assert_eq!(dec, sample);
        }
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(
            base64_decode("aGVs\nbG8g d29ybGQ=").unwrap(),
            b"hello world"
        );
    }

    #[test]
    fn qga_sync_exec_and_file_roundtrip_over_loopback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let mut stored_file = Vec::new();
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut buf = Vec::new();
                let mut polls = 0usize;
                loop {
                    buf.clear();
                    let n = match reader.read_until(b'\n', &mut buf) {
                        Ok(n) if n > 0 => n,
                        _ => break,
                    };
                    let _ = n;
                    let slice = if let Some(pos) = buf.iter().rposition(|&b| b == QGA_SENTINEL) {
                        &buf[pos + 1..]
                    } else {
                        &buf[..]
                    };
                    let req: Value = serde_json::from_slice(slice).unwrap();
                    let cmd = req["execute"].as_str().unwrap();
                    match cmd {
                        "guest-sync-delimited" => {
                            let id = req["arguments"]["id"].as_u64().unwrap();
                            // Emit a stale noise line first to prove sentinel sync filters it.
                            let _ = sock.write_all(b"{\"return\":\"stale\"}\n");
                            let mut reply = vec![QGA_SENTINEL];
                            reply.extend_from_slice(format!("{{\"return\":{id}}}\n").as_bytes());
                            let _ = sock.write_all(&reply);
                        }
                        "guest-ping" => {
                            let _ = sock.write_all(b"{\"return\":{}}\n");
                        }
                        "guest-exec" => {
                            let _ = sock.write_all(b"{\"return\":{\"pid\":77}}\n");
                        }
                        "guest-exec-status" => {
                            polls += 1;
                            if polls == 1 {
                                let _ = sock.write_all(b"{\"return\":{\"exited\":false}}\n");
                            } else {
                                let out = base64_encode(b"hello-from-guest\n");
                                let line = format!(
                                    "{{\"return\":{{\"exited\":true,\"exitcode\":0,\"out-data\":\"{out}\"}}}}\n"
                                );
                                let _ = sock.write_all(line.as_bytes());
                            }
                        }
                        "guest-file-open" => {
                            if req["arguments"]["mode"] == "wb" {
                                stored_file.clear();
                            }
                            let _ = sock.write_all(b"{\"return\":9}\n");
                        }
                        "guest-file-write" => {
                            let chunk =
                                base64_decode(req["arguments"]["buf-b64"].as_str().unwrap())
                                    .unwrap();
                            stored_file.extend_from_slice(&chunk);
                            let line = format!(
                                "{{\"return\":{{\"count\":{},\"eof\":false}}}}\n",
                                chunk.len()
                            );
                            let _ = sock.write_all(line.as_bytes());
                        }
                        "guest-file-read" => {
                            let b64 = base64_encode(&stored_file);
                            let line = format!(
                                "{{\"return\":{{\"count\":{},\"buf-b64\":\"{b64}\",\"eof\":true}}}}\n",
                                stored_file.len()
                            );
                            let _ = sock.write_all(line.as_bytes());
                        }
                        "guest-file-close" => {
                            let _ = sock.write_all(b"{\"return\":{}}\n");
                        }
                        other => panic!("unexpected mock QGA command: {other}"),
                    }
                    let _ = sock.flush();
                }
            }
        });

        assert!(ping(port));

        let res = exec(
            port,
            "/usr/bin/echo",
            &["hi"],
            &[],
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, b"hello-from-guest\n");

        let payload: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        write_file(port, "/tmp/test.bin", &payload).unwrap();
        let read_back = read_file(port, "/tmp/test.bin").unwrap();
        assert_eq!(read_back, payload);

        server.join().unwrap();
    }
}
