use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::cli::MouseButton;

struct QmpSession {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl QmpSession {
    fn connect(qmp_port: u16) -> Result<Self> {
        if qmp_port == 0 {
            bail!("invalid QMP port 0");
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, qmp_port));
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
            .with_context(|| format!("failed to connect to QMP at {addr}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let reader = BufReader::new(stream.try_clone()?);
        let mut sess = Self { stream, reader };
        let mut greeting = String::new();
        let _ = sess.reader.read_line(&mut greeting)?;
        sess.execute_raw("{\"execute\":\"qmp_capabilities\"}")?;
        Ok(sess)
    }

    fn read_reply(&mut self) -> Result<Value> {
        let mut line = String::new();
        for _ in 0..64 {
            line.clear();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                bail!("QMP connection closed unexpectedly");
            }
            let val: Value = serde_json::from_str(&line)
                .with_context(|| format!("invalid QMP JSON reply: {line:?}"))?;
            if val.get("event").is_some() {
                continue;
            }
            if let Some(err) = val.get("error") {
                let desc = err
                    .get("desc")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown QMP error");
                let class = err.get("class").and_then(Value::as_str).unwrap_or("Error");
                bail!("QMP command failed ({class}): {desc}");
            }
            return Ok(val.get("return").cloned().unwrap_or(Value::Null));
        }
        bail!("QMP returned too many asynchronous events without a command reply")
    }

    fn execute_raw(&mut self, command_json: &str) -> Result<Value> {
        self.stream
            .write_all(format!("{command_json}\n").as_bytes())?;
        self.stream.flush()?;
        self.read_reply()
    }

    fn execute(&mut self, cmd: &str, args: Option<Value>) -> Result<Value> {
        let payload = match args {
            Some(a) => json!({ "execute": cmd, "arguments": a }),
            None => json!({ "execute": cmd }),
        };
        self.execute_raw(&payload.to_string())
    }
}

pub fn send_command(qmp_port: u16, command_json: &str) -> Result<Value> {
    let mut sess = QmpSession::connect(qmp_port)?;
    sess.execute_raw(command_json)
}

pub fn quit(qmp_port: u16) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    let _ = sess.execute("quit", None);
    Ok(())
}

pub fn system_powerdown(qmp_port: u16) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    let _ = sess.execute("system_powerdown", None)?;
    Ok(())
}

/// Capture the guest framebuffer via QMP `screendump` and convert P6 PPM to PNG.
pub fn screendump_png(qmp_port: u16, tmp_ppm: &Path, qemu_path_arg: &str) -> Result<Vec<u8>> {
    let mut sess = QmpSession::connect(qmp_port)?;
    sess.execute("screendump", Some(json!({ "filename": qemu_path_arg })))?;
    let raw = fs::read(tmp_ppm).context("QMP screendump did not produce a PPM file")?;
    let _ = fs::remove_file(tmp_ppm);
    ppm_p6_to_png(&raw)
}

pub fn ppm_p6_to_png(ppm: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let mut tokens: Vec<String> = Vec::new();
    while tokens.len() < 4 && pos < ppm.len() {
        while pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < ppm.len() && ppm[pos] == b'#' {
            while pos < ppm.len() && ppm[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < ppm.len() && !ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if start < pos {
            tokens.push(String::from_utf8_lossy(&ppm[start..pos]).to_string());
        }
    }
    if tokens.len() < 4 || tokens[0] != "P6" {
        bail!("unsupported QMP screendump format (expected P6 PPM)");
    }
    if pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let width: u32 = tokens[1].parse()?;
    let height: u32 = tokens[2].parse()?;
    let rgb = &ppm[pos..];
    let expected = (width as usize) * (height as usize) * 3;
    if rgb.len() < expected {
        bail!("truncated PPM screendump");
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&rgb[..expected])?;
    }
    Ok(out)
}

/// Map pixel coordinate `val` within `[0, max_dim)` to QEMU `usb-tablet` range `0..=32767`.
pub fn scale_abs_coord(val: u32, max_dim: u32) -> i64 {
    if max_dim <= 1 {
        return 0;
    }
    let clamped = val.min(max_dim - 1) as u64;
    ((clamped * 32767) / (max_dim as u64 - 1)) as i64
}

fn qmp_button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn abs_events(x: u32, y: u32, width: u32, height: u32) -> Vec<Value> {
    vec![
        json!({ "type": "abs", "data": { "axis": "x", "value": scale_abs_coord(x, width) } }),
        json!({ "type": "abs", "data": { "axis": "y", "value": scale_abs_coord(y, height) } }),
    ]
}

pub fn pointer_move(qmp_port: u16, x: u32, y: u32, width: u32, height: u32) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    sess.execute(
        "input-send-event",
        Some(json!({ "events": abs_events(x, y, width, height) })),
    )?;
    Ok(())
}

pub fn pointer_click(
    qmp_port: u16,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    button: MouseButton,
    double: bool,
) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    let btn = qmp_button_name(button);

    sess.execute(
        "input-send-event",
        Some(json!({ "events": abs_events(x, y, width, height) })),
    )?;
    thread::sleep(Duration::from_millis(25));

    let clicks = if double { 2 } else { 1 };
    for idx in 0..clicks {
        sess.execute(
            "input-send-event",
            Some(json!({ "events": [{ "type": "btn", "data": { "button": btn, "down": true } }] })),
        )?;
        thread::sleep(Duration::from_millis(35));
        sess.execute(
            "input-send-event",
            Some(
                json!({ "events": [{ "type": "btn", "data": { "button": btn, "down": false } }] }),
            ),
        )?;
        if idx + 1 < clicks {
            thread::sleep(Duration::from_millis(60));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn pointer_drag(
    qmp_port: u16,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    width: u32,
    height: u32,
    button: MouseButton,
    steps: u32,
) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    let btn = qmp_button_name(button);
    let steps = steps.clamp(2, 120);

    sess.execute(
        "input-send-event",
        Some(json!({ "events": abs_events(x1, y1, width, height) })),
    )?;
    thread::sleep(Duration::from_millis(25));

    sess.execute(
        "input-send-event",
        Some(json!({ "events": [{ "type": "btn", "data": { "button": btn, "down": true } }] })),
    )?;
    thread::sleep(Duration::from_millis(30));

    for i in 1..=steps {
        let t = f64::from(i) / f64::from(steps);
        let cx = (f64::from(x1) + (f64::from(x2) - f64::from(x1)) * t).round() as u32;
        let cy = (f64::from(y1) + (f64::from(y2) - f64::from(y1)) * t).round() as u32;
        sess.execute(
            "input-send-event",
            Some(json!({ "events": abs_events(cx, cy, width, height) })),
        )?;
        thread::sleep(Duration::from_millis(12));
    }

    sess.execute(
        "input-send-event",
        Some(json!({ "events": [{ "type": "btn", "data": { "button": btn, "down": false } }] })),
    )?;
    Ok(())
}

pub fn pointer_scroll(
    qmp_port: u16,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    delta: f64,
) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    sess.execute(
        "input-send-event",
        Some(json!({ "events": abs_events(x, y, width, height) })),
    )?;
    thread::sleep(Duration::from_millis(20));

    let btn = if delta >= 0.0 {
        "wheel-down"
    } else {
        "wheel-up"
    };
    let steps = (delta.abs() / 15.0).round().clamp(1.0, 20.0) as usize;
    for _ in 0..steps {
        sess.execute(
            "input-send-event",
            Some(json!({ "events": [
                { "type": "btn", "data": { "button": btn, "down": true } },
                { "type": "btn", "data": { "button": btn, "down": false } }
            ] })),
        )?;
        thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}

/// Convert a human-friendly key combo like `Super+Shift+Return` or `Escape` into QEMU `qcode` names.
pub fn combo_to_qcodes(combo: &str) -> Result<(Vec<&'static str>, Vec<String>)> {
    let parts: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("empty key combo");
    }

    let mut modifiers: Vec<&'static str> = Vec::new();
    let mut keys: Vec<String> = Vec::new();

    for (idx, raw) in parts.iter().enumerate() {
        let lower = raw.to_ascii_lowercase();
        let is_last = idx + 1 == parts.len();
        let mapped_mod = match lower.as_str() {
            "ctrl" | "control" => Some("ctrl"),
            "alt" | "meta" => Some("alt"),
            "shift" => Some("shift"),
            "super" | "logo" | "win" | "cmd" => Some("meta_l"),
            _ => None,
        };

        if let Some(m) = mapped_mod {
            if is_last && keys.is_empty() && modifiers.is_empty() {
                keys.push(m.to_string());
            } else {
                modifiers.push(m);
            }
        } else {
            keys.push(normalize_qcode(&lower)?);
        }
    }

    if keys.is_empty() {
        bail!("key combo {:?} contains only modifiers", combo);
    }
    Ok((modifiers, keys))
}

fn normalize_qcode(lower: &str) -> Result<String> {
    let mapped = match lower {
        "enter" | "return" | "ret" => "ret",
        "esc" | "escape" => "esc",
        "tab" => "tab",
        "space" | "spc" => "spc",
        "backspace" | "bs" => "backspace",
        "delete" | "del" => "delete",
        "insert" | "ins" => "insert",
        "up" => "up",
        "down" => "down",
        "left" => "left",
        "right" => "right",
        "home" => "home",
        "end" => "end",
        "pageup" | "pgup" => "pgup",
        "pagedown" | "pgdn" => "pgdn",
        "comma" | "," => "comma",
        "period" | "dot" | "." => "dot",
        "slash" | "/" => "slash",
        "backslash" | "\\" => "backslash",
        "minus" | "-" => "minus",
        "equal" | "=" => "equal",
        "semicolon" | ";" => "semicolon",
        "apostrophe" | "'" => "apostrophe",
        "grave" | "`" => "grave_accent",
        "bracket_left" | "[" => "bracket_left",
        "bracket_right" | "]" => "bracket_right",
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            lower
        }
        s if s.len() == 1 && s.bytes().all(|b| b.is_ascii_alphanumeric()) => s,
        other => bail!("unsupported QMP key name: {other:?}"),
    };
    Ok(mapped.to_string())
}

fn key_event(qcode: &str, down: bool) -> Value {
    json!({
        "type": "key",
        "data": {
            "key": { "type": "qcode", "data": qcode },
            "down": down
        }
    })
}

pub fn send_key_combo(qmp_port: u16, combo: &str) -> Result<()> {
    let (modifiers, keys) = combo_to_qcodes(combo)?;
    let mut sess = QmpSession::connect(qmp_port)?;

    let mut down_events = Vec::new();
    for m in &modifiers {
        down_events.push(key_event(m, true));
    }
    for k in &keys {
        down_events.push(key_event(k, true));
    }
    sess.execute("input-send-event", Some(json!({ "events": down_events })))?;
    thread::sleep(Duration::from_millis(35));

    let mut up_events = Vec::new();
    for k in keys.iter().rev() {
        up_events.push(key_event(k, false));
    }
    for m in modifiers.iter().rev() {
        up_events.push(key_event(m, false));
    }
    sess.execute("input-send-event", Some(json!({ "events": up_events })))?;
    Ok(())
}

/// Fallback hardware-HID ASCII typing over QMP (works on pre-login TTY, installer, and greeter).
pub fn type_ascii(qmp_port: u16, text: &str) -> Result<()> {
    let mut sess = QmpSession::connect(qmp_port)?;
    for ch in text.chars() {
        let Some((shift, qcode)) = char_to_qcode(ch) else {
            bail!("character {ch:?} cannot be typed via QMP HID fallback (needs Wayland wtype)");
        };
        let mut events = Vec::new();
        if shift {
            events.push(key_event("shift", true));
        }
        events.push(key_event(qcode, true));
        events.push(key_event(qcode, false));
        if shift {
            events.push(key_event("shift", false));
        }
        sess.execute("input-send-event", Some(json!({ "events": events })))?;
        thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

fn char_to_qcode(ch: char) -> Option<(bool, &'static str)> {
    Some(match ch {
        'a' => (false, "a"),
        'b' => (false, "b"),
        'c' => (false, "c"),
        'd' => (false, "d"),
        'e' => (false, "e"),
        'f' => (false, "f"),
        'g' => (false, "g"),
        'h' => (false, "h"),
        'i' => (false, "i"),
        'j' => (false, "j"),
        'k' => (false, "k"),
        'l' => (false, "l"),
        'm' => (false, "m"),
        'n' => (false, "n"),
        'o' => (false, "o"),
        'p' => (false, "p"),
        'q' => (false, "q"),
        'r' => (false, "r"),
        's' => (false, "s"),
        't' => (false, "t"),
        'u' => (false, "u"),
        'v' => (false, "v"),
        'w' => (false, "w"),
        'x' => (false, "x"),
        'y' => (false, "y"),
        'z' => (false, "z"),
        'A' => (true, "a"),
        'B' => (true, "b"),
        'C' => (true, "c"),
        'D' => (true, "d"),
        'E' => (true, "e"),
        'F' => (true, "f"),
        'G' => (true, "g"),
        'H' => (true, "h"),
        'I' => (true, "i"),
        'J' => (true, "j"),
        'K' => (true, "k"),
        'L' => (true, "l"),
        'M' => (true, "m"),
        'N' => (true, "n"),
        'O' => (true, "o"),
        'P' => (true, "p"),
        'Q' => (true, "q"),
        'R' => (true, "r"),
        'S' => (true, "s"),
        'T' => (true, "t"),
        'U' => (true, "u"),
        'V' => (true, "v"),
        'W' => (true, "w"),
        'X' => (true, "x"),
        'Y' => (true, "y"),
        'Z' => (true, "z"),
        '0' => (false, "0"),
        '1' => (false, "1"),
        '2' => (false, "2"),
        '3' => (false, "3"),
        '4' => (false, "4"),
        '5' => (false, "5"),
        '6' => (false, "6"),
        '7' => (false, "7"),
        '8' => (false, "8"),
        '9' => (false, "9"),
        ' ' => (false, "spc"),
        '\n' => (false, "ret"),
        '\t' => (false, "tab"),
        '-' => (false, "minus"),
        '_' => (true, "minus"),
        '=' => (false, "equal"),
        '+' => (true, "equal"),
        '[' => (false, "bracket_left"),
        '{' => (true, "bracket_left"),
        ']' => (false, "bracket_right"),
        '}' => (true, "bracket_right"),
        '\\' => (false, "backslash"),
        '|' => (true, "backslash"),
        ';' => (false, "semicolon"),
        ':' => (true, "semicolon"),
        '\'' => (false, "apostrophe"),
        '"' => (true, "apostrophe"),
        ',' => (false, "comma"),
        '<' => (true, "comma"),
        '.' => (false, "dot"),
        '>' => (true, "dot"),
        '/' => (false, "slash"),
        '?' => (true, "slash"),
        '`' => (false, "grave_accent"),
        '~' => (true, "grave_accent"),
        '!' => (true, "1"),
        '@' => (true, "2"),
        '#' => (true, "3"),
        '$' => (true, "4"),
        '%' => (true, "5"),
        '^' => (true, "6"),
        '&' => (true, "7"),
        '*' => (true, "8"),
        '(' => (true, "9"),
        ')' => (true, "0"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn converts_ppm_p6_to_valid_png() {
        let mut ppm = b"P6\n2 2\n255\n".to_vec();
        ppm.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        let png_bytes = ppm_p6_to_png(&ppm).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let reader = dec.read_info().unwrap();
        assert_eq!(reader.info().width, 2);
        assert_eq!(reader.info().height, 2);
    }

    #[test]
    fn scales_abs_coords_accurately() {
        assert_eq!(scale_abs_coord(0, 1280), 0);
        assert_eq!(scale_abs_coord(1279, 1280), 32767);
        assert_eq!(scale_abs_coord(640, 1280), 16396);
        assert_eq!(scale_abs_coord(9999, 1280), 32767);
    }

    #[test]
    fn maps_key_combos_to_qcodes() {
        assert_eq!(
            combo_to_qcodes("Super+Shift+Return").unwrap(),
            (vec!["meta_l", "shift"], vec!["ret".to_string()])
        );
        assert_eq!(
            combo_to_qcodes("Escape").unwrap(),
            (vec![], vec!["esc".to_string()])
        );
        assert_eq!(
            combo_to_qcodes("Super").unwrap(),
            (vec![], vec!["meta_l".to_string()])
        );
        assert!(combo_to_qcodes("").is_err());
    }

    #[test]
    fn qmp_sends_pointer_and_key_events_over_loopback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let mut received_cmds = Vec::new();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                let _ = sock.write_all(b"{\"QMP\":{\"version\":{}}}\n");
                let _ = sock.flush();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut line = String::new();
                while matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let cmd = v["execute"].as_str().unwrap().to_string();
                    received_cmds.push(cmd);
                    // Emit an async event before replying to verify event skipping.
                    let _ = sock.write_all(b"{\"event\":\"RTC_CHANGE\"}\n");
                    let _ = sock.write_all(b"{\"return\":{}}\n");
                    let _ = sock.flush();
                    line.clear();
                }
            }
            received_cmds
        });

        pointer_click(port, 640, 400, 1280, 800, MouseButton::Left, false).unwrap();
        send_key_combo(port, "Ctrl+c").unwrap();

        let cmds = server.join().unwrap();
        assert!(
            cmds.iter()
                .filter(|c| c.as_str() == "input-send-event")
                .count()
                >= 5
        );
    }
}
