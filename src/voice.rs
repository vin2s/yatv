//! Alice's local IPC (Quasar) on 127.0.0.1:9875 — YATV listens to it directly,
//! so it works without yatv. The wire format is a u32 little-endian length
//! followed by a protobuf-like message {252: payload, 253: type}.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{SocketAddr, TcpStream},
    sync::{mpsc::Sender, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::{action::normalize, Cmd};

pub const ADDRESS: &str = "127.0.0.1:9875";
const MAX_FRAME: usize = 512 * 1024;

/// «найди фильм колобок на втором этаже» → (command, "на втором этаже").
/// Only a trailing «на …» of at most three words is a TV hint; app aliases
/// like «на делюкс» are handled by the parser separately.
pub fn split_tv_hint(text: &str) -> (String, String) {
    // `rfind` on an ASCII needle always lands on a UTF-8 char boundary.
    let at = match text.rfind(" на ") {
        Some(i) => i,
        None => return (text.to_owned(), String::new()),
    };
    // " на " is 6 bytes in UTF-8 (space + 2 Cyrillic letters + space).
    let tail = match text.get(at + 6..) {
        Some(t) => t.trim(),
        None => return (text.to_owned(), String::new()),
    };
    let head = match text.get(..at) {
        Some(h) => h.trim(),
        None => return (text.to_owned(), String::new()),
    };
    if tail.is_empty() || tail.split_whitespace().count() > 3 || head.is_empty() {
        return (text.to_owned(), String::new());
    }
    (head.to_owned(), format!("на {tail}"))
}

static LAST_DISPATCHED: Mutex<Option<(String, Instant)>> = Mutex::new(None);

fn dispatch_phrase(raw: &str, tx: &Sender<Cmd>, source: &str) {
    let full = normalize(raw);
    if full.is_empty() {
        return;
    }
    // Deduplicate across 9875 IPC and maind.log (both fire on firmware <=1.376).
    {
        let mut guard = LAST_DISPATCHED.lock().unwrap();
        if let Some((ref prev, at)) = *guard {
            if prev == &full && at.elapsed() < Duration::from_millis(2500) {
                return;
            }
        }
        *guard = Some((full.clone(), Instant::now()));
    }
    eprintln!("voice({source}): phrase {full:?}");
    let lower = full.to_lowercase();
    let is_plan = lower.contains("планы") || lower.contains("задач") || lower.contains("дела")
        || lower.contains("расписан") || lower.contains("напомни") || lower.contains("добавь")
        || lower.contains("дедлайн") || lower.contains("срок") || lower.contains("календар");
    let (phrase, tv_hint) = if is_plan { (full.clone(), String::new()) } else { split_tv_hint(&full) };
    if phrase.is_empty() {
        return;
    }
    let (reply_tx, _reply_rx) = std::sync::mpsc::channel();
    let _ = tx.send(Cmd::Phrase(phrase, tv_hint, reply_tx));
}

fn extract_maind_phrase(line: &str) -> Option<&str> {
    let marker = "onAliceStateChanged: BUSY, recognizedPhrase='";
    let at = line.find(marker)?;
    let rest = &line[at + marker.len()..];
    let end = rest.find('\'')?;
    let phrase = rest[..end].trim();
    if phrase.is_empty() || phrase.len() > 512 { None } else { Some(phrase) }
}

fn watch_maind_log(tx: Sender<Cmd>) {
    const PATH: &str = "/data/quasar/daemons_logs/maind.log";
    thread::spawn(move || {
        let mut pos: u64 = 0;
        let mut initialized = false;
        loop {
            match File::open(PATH) {
                Ok(mut f) => {
                    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                    if !initialized {
                        pos = len;
                        initialized = true;
                    } else if len < pos {
                        // Log rotated (maind.log rotates at ~110 KB).
                        pos = 0;
                    }
                    if len > pos && f.seek(SeekFrom::Start(pos)).is_ok() {
                        let mut reader = BufReader::new(f);
                        let mut line = String::new();
                        while let Ok(n) = reader.read_line(&mut line) {
                            if n == 0 {
                                break;
                            }
                            pos += n as u64;
                            if let Some(phrase) = extract_maind_phrase(&line) {
                                dispatch_phrase(phrase, &tx, "log");
                            }
                            line.clear();
                        }
                    }
                }
                Err(_) => {
                    initialized = false;
                    pos = 0;
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
    });
}

pub fn watch(tx: Sender<Cmd>) {
    watch_maind_log(tx.clone());
    thread::spawn(move || {
        let address: SocketAddr = ADDRESS.parse().expect("address");
        loop {
            // A fresh `seen` per connection: the request ids come from maind and
            // start over when it restarts, so ids kept from an older connection
            // would drop brand-new phrases as «duplicates».
            let mut seen: VecDeque<Vec<u8>> = VecDeque::new();
            match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
                Ok(mut socket) => {
                    eprintln!("voice: connected to Alice");
                    let result = read_frames(&mut socket, &tx, &mut seen);
                    eprintln!("voice: connection lost ({result:?}); retrying");
                }
                Err(_) => {}
            }
            thread::sleep(Duration::from_secs(2));
        }
    });
}

// ---- minimal protobuf reader/writer (the same as yatv's, field 253 needs
// a multi-byte varint tag: a one-byte tag silently broke Alice's state frames).

fn varint(data: &[u8], offset: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *data.get(*offset)?;
        *offset += 1;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn field(data: &[u8], wanted: u64) -> Option<Value<'_>> {
    let mut offset = 0;
    while offset < data.len() {
        let key = varint(data, &mut offset)?;
        if key >> 3 == 0 {
            return None;
        }
        let value = match key & 7 {
            0 => Value::Number(varint(data, &mut offset)?),
            2 => {
                let len = usize::try_from(varint(data, &mut offset)?).ok()?;
                let end = offset.checked_add(len)?;
                let bytes = data.get(offset..end)?;
                offset = end;
                Value::Bytes(bytes)
            }
            1 | 5 => {
                offset = offset.checked_add(if key & 7 == 1 { 8 } else { 4 })?;
                if offset > data.len() {
                    return None;
                }
                continue;
            }
            _ => return None,
        };
        if key >> 3 == wanted {
            return Some(value);
        }
    }
    None
}

fn bytes(data: &[u8], n: u64) -> Option<&[u8]> {
    match field(data, n)? {
        Value::Bytes(v) => Some(v),
        Value::Number(_) => None,
    }
}

fn number(data: &[u8], n: u64) -> Option<u64> {
    match field(data, n)? {
        Value::Number(v) => Some(v),
        Value::Bytes(_) => None,
    }
}

fn put_var(out: &mut Vec<u8>, mut v: u64) {
    while v >= 128 {
        out.push((v as u8 & 127) | 128);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_number(out: &mut Vec<u8>, field: u64, value: u64) {
    put_var(out, field << 3);
    put_var(out, value);
}

fn put_bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    put_var(out, (field << 3) | 2);
    put_var(out, value.len() as u64);
    out.extend_from_slice(value);
}

/// Stops Alice's own answer to the phrase YATV took over. Without this she
/// says «не нашла ничего подобного» / «воспроизведение не поддерживается»
/// over the action we perform: the cancel is the same frame yatv sends.
pub fn cancel_alice() {
    let frame = rpc("AliceCapability", 8, &[8, 3]);
    let address: SocketAddr = ADDRESS.parse().expect("address");
    if let Ok(mut socket) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) {
        let _ = socket.write_all(&frame);
        let _ = socket.shutdown(std::net::Shutdown::Write);
    }
}

fn rpc(capability: &str, field_id: u64, method: &[u8]) -> Vec<u8> {
    let mut remoting = Vec::new();
    put_bytes(&mut remoting, 7, capability.as_bytes());
    put_bytes(&mut remoting, field_id, method);
    let mut message = Vec::new();
    put_bytes(&mut message, 252, &remoting);
    put_number(&mut message, 253, 210);
    let mut frame = (message.len() as u32).to_le_bytes().to_vec();
    frame.extend(message);
    frame
}

fn read_frames(
    socket: &mut TcpStream,
    tx: &Sender<Cmd>,
    seen: &mut VecDeque<Vec<u8>>,
) -> io::Result<()> {
    let mut data = Vec::new();
    loop {
        let mut len = [0u8; 4];
        socket.read_exact(&mut len)?;
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > MAX_FRAME {
            return Err(io::Error::other("bad frame"));
        }
        data.resize(n, 0);
        socket.read_exact(&mut data)?;

        // Alice's state frames (type 3).
        if number(&data, 253) != Some(3) {
            continue;
        }
        let Some(state) = bytes(&data, 252) else { continue };

        if !matches!(number(state, 1), Some(1 | 3)) {
            continue;
        }
        let Some(result) = bytes(state, 15) else { continue };
        if number(result, 2) != Some(1) || number(result, 4) != Some(1) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes(result, 1).unwrap_or_default()) else {
            continue;
        };
        let phrase = text.trim().to_owned();
        if phrase.is_empty() || phrase.len() > 512 {
            continue;
        }
        // maind sends the SAME final frame twice with one request-id (field 7).
        // Deduplicate by that id for every phrase — including short commands.
        // The old guard only deduped phrases longer than 60 chars, so «какие
        // планы» was handled (and spoken) twice. Keep a bounded window.
        let request_key = bytes(state, 7)
            .map(|b| b.to_vec())
            .unwrap_or_else(|| [bytes(state, 2).unwrap_or_default(), phrase.as_bytes()].concat());
        if !request_key.is_empty() && seen.contains(&request_key) {
            continue;
        }
        seen.push_back(request_key);
        if seen.len() > 64 {
            seen.pop_front();
        }
        dispatch_phrase(&phrase, tx, "ipc");
    }
}

/// Says an answer through Alice's TTS. Never blocks the controller.
pub fn say(text: String) {
    thread::spawn(move || {
        // After the phrase is cancelled (up to ~700 ms), otherwise the cancel
        // swallows our own TTS and stock Alice answers instead.
        thread::sleep(Duration::from_millis(1100));
        if let Err(e) = speak(&text, None) {
            eprintln!("say: {text:?}: {e}");
        }
    });
}

/// Says it and returns when she is done — for a sequence of brief phrases.
/// Returns `false` if playback was interrupted (user said «стоп» or «Алиса…»).
pub fn say_wait_gen(text: &str, brief_gen: u64) -> bool {
    match speak(text, Some(brief_gen)) {
        Ok(completed) => completed,
        Err(e) => {
            eprintln!("say: {text:?}: {e}");
            false
        }
    }
}

/// Returns `Ok(true)` if TTS finished naturally, `Ok(false)` if interrupted.
fn speak(text: &str, brief_gen: Option<u64>) -> io::Result<bool> {
    let stopped = || brief_gen.is_some_and(|g| crate::brief::current_generation() != g);
    if stopped() {
        cancel_alice();
        return Ok(false);
    }
    let address: SocketAddr = ADDRESS.parse().expect("address");
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;

    let mut directive = Vec::new();
    put_bytes(&mut directive, 1, text.as_bytes());
    put_number(&mut directive, 2, 1);
    let mut method = Vec::new();
    put_number(&mut method, 1, 18); // START_VOCALIZE
    put_number(&mut method, 3, 1); // send events
    put_bytes(&mut method, 13, &directive);
    let mut subscribe = Vec::new();
    put_bytes(&mut subscribe, 1, b"AliceCapability");

    let mut frames = rpc("AliceCapability", 20, &subscribe);
    frames.extend(rpc("AliceCapability", 8, &method));
    crate::log::add(&crate::state_dir(), "tts", &format!("Алиса говорит: {text}"));
    socket.write_all(&frames)?;

    let started = std::time::Instant::now();
    let mut last_activity = started;
    let mut data = Vec::new();
    // As on other controllers: wait for Alice's TTS state — 2 = speaking, then 0/6 = done.
    // If the firmware sends no state within 5 s, fall back to estimated speaking time
    // while still polling `stopped()` every 200 ms.
    let mut speaking = false;
    let mut spoke_at = std::time::Instant::now();
    let chars = text.chars().count() as u64;
    // Russian TTS speaks ~13-16 chars/s (60-75 ms/char); stopping way earlier
    // means the user interrupted TTS with local «стоп» (which sends no ASR text).
    let min_natural_ms = if chars >= 25 { chars * 30 } else { 0 };
    while started.elapsed() < Duration::from_secs(30) {
        if stopped() {
            cancel_alice();
            return Ok(false);
        }
        let mut len = [0u8; 4];
        match socket.read_exact(&mut len) {
            Ok(()) => {
                last_activity = std::time::Instant::now();
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                let quiet_limit = if speaking { Duration::from_secs(15) } else { Duration::from_secs(5) };
                if last_activity.elapsed() < quiet_limit {
                    continue;
                }
                // Some firmwares never send any TTS state. Keep the socket open
                // for the estimated speaking time, checking `stopped()` frequently.
                let takes = Duration::from_millis(1000 + chars * 1000 / 13);
                while started.elapsed() < takes {
                    if stopped() {
                        cancel_alice();
                        return Ok(false);
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                return Ok(true);
            }
            Err(e) => return Err(e),
        }
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > MAX_FRAME {
            return Ok(true);
        }
        data.resize(n, 0);
        socket.read_exact(&mut data)?;
        if number(&data, 253) == Some(3) {
            let state = bytes(&data, 252).unwrap_or_default();
            match number(state, 1) {
                Some(2) => {
                    if !speaking {
                        speaking = true;
                        spoke_at = std::time::Instant::now();
                    }
                }
                // User woke Alice («Алиса, стоп» / any command) mid-sentence.
                Some(1) if speaking => return Ok(false),
                Some(0 | 6) if speaking => {
                    let dur_ms = spoke_at.elapsed().as_millis() as u64;
                    return Ok(dur_ms >= min_natural_ms);
                }
                _ => {}
            }
            // The TTS events are also delivered in field 18 of the same state
            // frame: 6 = started, 1 = completed, 2/3/5 = cancelled/interrupted,
            // 4 = error. Some firmware versions only send these.
            if let Some(event) = bytes(state, 18) {
                match number(event, 1) {
                    Some(6) => {
                        if !speaking {
                            speaking = true;
                            spoke_at = std::time::Instant::now();
                        }
                    }
                    Some(1) if speaking => {
                        let dur_ms = spoke_at.elapsed().as_millis() as u64;
                        return Ok(dur_ms >= min_natural_ms);
                    }
                    Some(2 | 3 | 5) if speaking => return Ok(false),
                    Some(4) => return Err(io::Error::other("Алиса сообщила об ошибке TTS")),
                    _ => {}
                }
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_tv_hint() {
        assert_eq!(
            split_tv_hint("найди фильм колобок на втором этаже"),
            ("найди фильм колобок".into(), "на втором этаже".into())
        );
        assert_eq!(
            split_tv_hint("найди фильм колобок"),
            ("найди фильм колобок".into(), String::new())
        );
    }

    #[test]
    fn repeated_frame_has_same_request_id() {
        // maind sends the identical final frame twice with the same request-id
        // in field 7. The dedup must key on that id, so a repeated short
        // phrase («какие планы») is not handled twice.
        let request_id = b"5e4bb45f-4365-431a-aa45-7dfbe545e069";
        let phrase = "какие планы на завтра";
        let mut result = Vec::new();
        put_bytes(&mut result, 1, phrase.as_bytes());
        put_number(&mut result, 2, 1);
        put_number(&mut result, 4, 1);
        let mut state = Vec::new();
        put_number(&mut state, 1, 1);
        put_bytes(&mut state, 2, phrase.as_bytes());
        put_bytes(&mut state, 7, request_id);
        put_bytes(&mut state, 15, &result);
        let mut message = Vec::new();
        put_bytes(&mut message, 252, &state);
        put_number(&mut message, 253, 3);

        let st = bytes(&message, 252).unwrap();
        assert_eq!(bytes(st, 2), Some(phrase.as_bytes()));
        assert_eq!(bytes(st, 7), Some(&request_id[..]));
        // Two frames with this id → the second one is dropped by read_frames().
    }

    #[test]
    fn parses_a_recognized_phrase_frame() {
        // The wire shape yatv::recognized() uses:
        // state{1:1, 2:"request", 15:{1:"text", 2:1, 4:1}}
        let phrase = "найди фильм колобок на делюкс";
        let mut result = Vec::new();
        put_bytes(&mut result, 1, phrase.as_bytes());
        put_number(&mut result, 2, 1);
        put_number(&mut result, 4, 1);
        let mut state = Vec::new();
        put_number(&mut state, 1, 1);
        put_bytes(&mut state, 2, b"request-id");
        put_bytes(&mut state, 15, &result);
        let mut message = Vec::new();
        put_bytes(&mut message, 252, &state);
        put_number(&mut message, 253, 3);

        assert_eq!(number(&message, 253), Some(3));
        let st = bytes(&message, 252).unwrap();
        assert_eq!(number(st, 1), Some(1));
        let r = bytes(st, 15).unwrap();
        assert_eq!(number(r, 2), Some(1));
        assert_eq!(number(r, 4), Some(1));
        assert_eq!(bytes(r, 1), Some(phrase.as_bytes()));
        assert_eq!(bytes(st, 2), Some(&b"request-id"[..]));
    }
}
