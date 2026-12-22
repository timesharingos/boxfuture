//! End-to-end integration tests for the mail reminder / inbound sync feature.
//!
//! Everything is local: in-process loopback mock SMTP and IMAP servers, a memory (or
//! temp-file) SQLite database, and a per-test temp data directory for the DPAPI secret.
//! No external network, real mailbox or Windows scheduled task is touched.
//!
//! Tests deliberately cover both the public orchestration API (`save_settings`, `status`,
//! `sync_mail`, `ack_items`, `run_reminder_tick`, `send_test_mail`, `task::run_worker`)
//! and the protocol/MIME round-trip of the captured reminder mail.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{Duration as ChronoDuration, Local};

use boxfuture_lib::db;
use boxfuture_lib::domain::{month_of, AppError, Res};
use boxfuture_lib::mail::map::map_records;
use boxfuture_lib::mail::mime;
use boxfuture_lib::mail::protocol::{parse_payload, parse_subject};
use boxfuture_lib::mail::reminder::TickOutcome;
use boxfuture_lib::mail::secret;
use boxfuture_lib::mail::task;
use boxfuture_lib::mail::{
    ack_items, pending_items, run_reminder_tick, save_settings, send_test_mail, status, sync_mail,
    MailSettingsInput,
};

const ADDRESS: &str = "me@example.com";
const FRIEND: &str = "friend@example.com";
const STRANGER: &str = "stranger@example.com";
/// Includes spaces, quotes, a backslash and non-ASCII bytes to exercise IMAP LOGIN
/// quoting and the DPAPI secret round-trip.
const PASSWORD: &str = "p@ss w0rd!\"\\中文";
const SMTP_235: &[u8] = b"235 2.7.0 Authentication successful\r\n";
const SMTP_535: &[u8] = b"535 5.7.8 Authentication failed\r\n";

// ---------------------------------------------------------------------------
// Small test utilities
// ---------------------------------------------------------------------------

/// Fresh, per-test data directory under Cargo's target tmp dir.
fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("mail-flow-{name}"));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clean temp data dir");
    }
    std::fs::create_dir_all(&dir).expect("create temp data dir");
    dir
}

/// `Res<T>` whose `Ok` type is not `Debug` (the mail views only derive `Serialize`).
fn expect_err<T>(result: Res<T>, what: &str) -> AppError {
    match result {
        Ok(_) => panic!("{what}: expected an error, but the call succeeded"),
        Err(e) => e,
    }
}

/// Valid mail settings pointing at loopback mocks. Callers override individual fields.
fn mail_settings(smtp_port: u16, imap_port: u16) -> MailSettingsInput {
    MailSettingsInput {
        address: ADDRESS.to_string(),
        login: String::new(), // empty -> falls back to the address
        password: Some(PASSWORD.to_string()),
        smtp_host: "127.0.0.1".to_string(),
        smtp_port,
        smtp_security: "none".to_string(),
        imap_host: "127.0.0.1".to_string(),
        imap_port,
        imap_security: "none".to_string(),
        allowed_senders: FRIEND.to_string(),
        token: String::new(),
        reminder_enabled: true,
        reminder_time: "00:00".to_string(),
        reminder_account: "acc_daily".to_string(),
        reminder_pool: "recurring".to_string(),
        reminder_tag: "餐饮".to_string(),
        reminder_catchup: true,
    }
}

// ---------------------------------------------------------------------------
// Generic loopback server loop (accepts any number of connections)
// ---------------------------------------------------------------------------

struct LoopServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopServer {
    /// Bind an ephemeral loopback port and run `handler` on each accepted connection in
    /// its own thread, so several SMTP/IMAP clients (one per sync/tick) are supported.
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback mock listener");
        let port = listener.local_addr().expect("mock local addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking mock listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !stop_loop.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let h = Arc::clone(&handler);
                        thread::spawn(move || h(stream));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LoopServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Mock SMTP server
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SmtpState {
    /// Message wires captured between `DATA` and the `.\r\n` terminator (dot-stuffing intact).
    data: Vec<Vec<u8>>,
    /// Command lines seen on every connection (`AUTH PLAIN` payloads are redacted).
    commands: Vec<String>,
    connections: u32,
}

fn decode_plain(token: &str) -> Option<(String, String)> {
    let raw = STANDARD.decode(token.trim()).ok()?;
    if raw.first() != Some(&0) {
        return None;
    }
    let parts: Vec<&[u8]> = raw[1..].split(|&b| b == 0).collect();
    if parts.len() != 2 {
        return None;
    }
    Some((
        String::from_utf8_lossy(parts[0]).into_owned(),
        String::from_utf8_lossy(parts[1]).into_owned(),
    ))
}

/// Minimal ESMTP server: 220, EHLO (AUTH PLAIN LOGIN), AUTH PLAIN, MAIL/RCPT/DATA, QUIT.
/// The first `reject_connections` connections answer AUTH with 535 (for failure/retry tests).
fn smtp_handler(stream: TcpStream, state: Arc<Mutex<SmtpState>>, reject_connections: u32) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone smtp stream"));
    let mut writer = stream;
    let seq = {
        let mut st = state.lock().unwrap();
        st.connections += 1;
        st.connections
    };
    let reject_auth = seq <= reject_connections;
    let mut expect_plain_token = false;
    let mut data_mode = false;
    let mut data_wire: Vec<u8> = Vec::new();
    let _ = writer.write_all(b"220 mock.local ESMTP ready\r\n");
    let _ = writer.flush();

    loop {
        let mut raw = Vec::new();
        let n = match reader.read_until(b'\n', &mut raw) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        if data_mode {
            if raw == b".\r\n" || raw == b".\n" {
                data_mode = false;
                state
                    .lock()
                    .unwrap()
                    .data
                    .push(std::mem::take(&mut data_wire));
                let _ = writer.write_all(b"250 2.0.0 queued\r\n");
                let _ = writer.flush();
            } else {
                data_wire.extend_from_slice(&raw);
            }
            continue;
        }
        let line = String::from_utf8_lossy(&raw)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let upper = line.to_ascii_uppercase();
        // Never record the base64 AUTH payload (it contains the password).
        let logged = if upper.starts_with("AUTH PLAIN ") || expect_plain_token {
            "AUTH PLAIN <redacted>".to_string()
        } else {
            line.clone()
        };
        state.lock().unwrap().commands.push(logged);

        let mut reply: Vec<u8> = Vec::new();
        let mut quit = false;
        if expect_plain_token {
            expect_plain_token = false;
            let ok = !reject_auth
                && decode_plain(&line).is_some_and(|(l, p)| l == ADDRESS && p == PASSWORD);
            reply.extend_from_slice(if ok { SMTP_235 } else { SMTP_535 });
        } else if upper.starts_with("EHLO ") {
            reply.extend_from_slice(
                b"250-mock.local\r\n250-AUTH PLAIN LOGIN\r\n250-8BITMIME\r\n250 SIZE 10485760\r\n",
            );
        } else if upper == "AUTH PLAIN" {
            expect_plain_token = true;
            reply.extend_from_slice(b"334 \r\n");
        } else if upper.starts_with("AUTH PLAIN ") {
            let token = &line[11..];
            let ok = !reject_auth
                && decode_plain(token).is_some_and(|(l, p)| l == ADDRESS && p == PASSWORD);
            reply.extend_from_slice(if ok { SMTP_235 } else { SMTP_535 });
        } else if upper.starts_with("MAIL FROM:") {
            reply.extend_from_slice(b"250 2.1.0 OK\r\n");
        } else if upper.starts_with("RCPT TO:") {
            reply.extend_from_slice(b"250 2.1.5 OK\r\n");
        } else if upper == "DATA" {
            data_mode = true;
            data_wire.clear();
            reply.extend_from_slice(b"354 End data with <CR><LF>.<CR><LF>\r\n");
        } else if upper == "QUIT" {
            quit = true;
            reply.extend_from_slice(b"221 2.0.0 Bye\r\n");
        } else {
            reply.extend_from_slice(b"500 5.5.1 Unknown command\r\n");
        }
        if writer.write_all(&reply).is_err() {
            break;
        }
        let _ = writer.flush();
        if quit {
            break;
        }
    }
}

fn start_smtp(reject_connections: u32) -> (LoopServer, Arc<Mutex<SmtpState>>) {
    let state = Arc::new(Mutex::new(SmtpState::default()));
    let server = LoopServer::spawn({
        let state = Arc::clone(&state);
        move |stream| smtp_handler(stream, Arc::clone(&state), reject_connections)
    });
    (server, state)
}

/// Undo SMTP dot-stuffing on a captured DATA wire.
fn undot(wire: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(wire.len());
    let mut at_line_start = true;
    let mut i = 0;
    while i < wire.len() {
        if at_line_start && wire[i] == b'.' && i + 1 < wire.len() && wire[i + 1] == b'.' {
            out.push(b'.');
            i += 2;
            at_line_start = false;
        } else {
            out.push(wire[i]);
            at_line_start = wire[i] == b'\n';
            i += 1;
        }
    }
    out
}

/// The `index`-th captured mail, un-stuffed and ready for `mime::parse_message`.
fn captured_mail(state: &Arc<Mutex<SmtpState>>, index: usize) -> Vec<u8> {
    let wire = {
        let st = state.lock().unwrap();
        st.data.get(index).cloned()
    };
    let wire = wire.unwrap_or_else(|| {
        let count = state.lock().unwrap().data.len();
        panic!("expected captured mail #{index}, but only {count} were received")
    });
    undot(&wire)
}

// ---------------------------------------------------------------------------
// Mock IMAP server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ImapMail {
    uid: u64,
    raw: Vec<u8>,
}

impl ImapMail {
    fn new(uid: u64, raw: Vec<u8>) -> Self {
        Self { uid, raw }
    }
}

#[derive(Default)]
struct ImapState {
    uidvalidity: u64,
    mails: Vec<ImapMail>,
    commands: Vec<String>,
    search_commands: Vec<String>,
    fetch_commands: Vec<String>,
    login_attempts: u32,
    login_ok: bool,
    id_received: bool,
    id_before_select: bool,
    select_count: u32,
    logout_count: u32,
    unsafe_login_rejections: u32,
}

impl ImapState {
    fn uidnext(&self) -> u64 {
        self.mails.iter().map(|m| m.uid).max().unwrap_or(0) + 1
    }

    /// Answer `SINCE <date>` with every UID (the fixture dates are recent) and
    /// `UID <n>:*` with every UID `>= n`; other criteria return nothing.
    fn search_uids(&self, query: &str) -> Vec<u64> {
        let mut uids: Vec<u64> = self.mails.iter().map(|m| m.uid).collect();
        uids.sort_unstable();
        let q = query.trim();
        let upper = q.to_ascii_uppercase();
        if upper.starts_with("SINCE ") {
            uids
        } else if let Some(rest) = upper.strip_prefix("UID ") {
            let first = rest
                .split(':')
                .next()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(1);
            uids.into_iter().filter(|u| *u >= first).collect()
        } else {
            Vec::new()
        }
    }
}

/// Parse one quoted-string at the start of `s`; returns (value, remainder).
fn parse_quoted(s: &str) -> Option<(String, &str)> {
    let mut chars = s.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return None;
    }
    let mut out = String::new();
    let mut escaped = false;
    for (i, ch) in chars {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some((out, &s[i + 1..])),
            c => out.push(c),
        }
    }
    None
}

fn parse_login_args(args: &str) -> Option<(String, String)> {
    let (user, rest) = parse_quoted(args)?;
    let (pass, tail) = parse_quoted(rest.trim_start())?;
    if tail.trim().is_empty() {
        Some((user, pass))
    } else {
        None
    }
}

/// Minimal IMAP4rev1 server for the sync flow: CAPABILITY (advertises ID), LOGIN,
/// RFC 2971 ID (must precede SELECT, otherwise `NO Unsafe Login`), SELECT, STATUS,
/// `UID SEARCH SINCE`, `UID SEARCH UID n:*`, `UID FETCH ... BODY.PEEK[...]` literals, LOGOUT.
fn imap_handler(stream: TcpStream, state: Arc<Mutex<ImapState>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone imap stream"));
    let mut writer = stream;
    let mut logged_in = false;
    let mut seen_id = false;
    let _ = writer.write_all(b"* OK [CAPABILITY IMAP4rev1 ID] mock IMAP ready\r\n");
    let _ = writer.flush();

    loop {
        let mut raw = Vec::new();
        let n = match reader.read_until(b'\n', &mut raw) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&raw)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        state.lock().unwrap().commands.push(line.clone());
        let Some((tag, command)) = line.split_once(' ') else {
            let _ = writer.write_all(format!("{line} BAD malformed command\r\n").as_bytes());
            let _ = writer.flush();
            continue;
        };
        let (verb, args) = match command.split_once(' ') {
            Some((v, a)) => (v.to_ascii_uppercase(), a),
            None => (command.to_ascii_uppercase(), ""),
        };
        let mut reply: Vec<u8> = Vec::new();
        let mut quit = false;

        match verb.as_str() {
            "CAPABILITY" => {
                reply.extend_from_slice(b"* CAPABILITY IMAP4rev1 ID\r\n");
                reply.extend_from_slice(format!("{tag} OK CAPABILITY completed\r\n").as_bytes());
            }
            "LOGIN" => {
                let creds = parse_login_args(args);
                let ok = creds
                    .as_ref()
                    .is_some_and(|(u, p)| u == ADDRESS && p == PASSWORD);
                {
                    let mut st = state.lock().unwrap();
                    st.login_attempts += 1;
                    if ok {
                        st.login_ok = true;
                    }
                }
                if ok {
                    logged_in = true;
                    reply.extend_from_slice(format!("{tag} OK LOGIN completed\r\n").as_bytes());
                } else {
                    reply.extend_from_slice(
                        format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                            .as_bytes(),
                    );
                }
            }
            "ID" => {
                seen_id = true;
                state.lock().unwrap().id_received = true;
                reply.extend_from_slice(b"* ID (\"name\" \"boxfuture\")\r\n");
                reply.extend_from_slice(format!("{tag} OK ID completed\r\n").as_bytes());
            }
            "SELECT" => {
                if !logged_in {
                    reply.extend_from_slice(format!("{tag} NO Not authenticated\r\n").as_bytes());
                } else if !seen_id {
                    state.lock().unwrap().unsafe_login_rejections += 1;
                    reply.extend_from_slice(
                        format!(
                            "{tag} NO [UNAVAILABLE] Unsafe Login. Please send ID before SELECT\r\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    let (uidvalidity, uidnext, exists) = {
                        let st = state.lock().unwrap();
                        (st.uidvalidity, st.uidnext(), st.mails.len())
                    };
                    {
                        let mut st = state.lock().unwrap();
                        st.select_count += 1;
                        st.id_before_select = seen_id;
                    }
                    reply.extend_from_slice(
                        format!(
                            "* {exists} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {uidvalidity}] UIDs valid\r\n* OK [UIDNEXT {uidnext}] Predicted next UID\r\n* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n"
                        )
                        .as_bytes(),
                    );
                    reply.extend_from_slice(
                        format!("{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes(),
                    );
                }
            }
            "STATUS" => {
                let (uidvalidity, uidnext) = {
                    let st = state.lock().unwrap();
                    (st.uidvalidity, st.uidnext())
                };
                reply.extend_from_slice(
                    format!("* STATUS \"INBOX\" (UIDVALIDITY {uidvalidity} UIDNEXT {uidnext})\r\n")
                        .as_bytes(),
                );
                reply.extend_from_slice(format!("{tag} OK STATUS completed\r\n").as_bytes());
            }
            "UID" => {
                let (sub, rest) = args.split_once(' ').unwrap_or((args, ""));
                match sub.to_ascii_uppercase().as_str() {
                    "SEARCH" => {
                        let clean = rest.trim().to_string();
                        let uids = {
                            let mut st = state.lock().unwrap();
                            st.search_commands.push(clean.clone());
                            st.search_uids(&clean)
                        };
                        let mut line = String::from("* SEARCH");
                        for uid in &uids {
                            line.push(' ');
                            line.push_str(&uid.to_string());
                        }
                        line.push_str("\r\n");
                        reply.extend_from_slice(line.as_bytes());
                        reply
                            .extend_from_slice(format!("{tag} OK SEARCH completed\r\n").as_bytes());
                    }
                    "FETCH" => {
                        let uid: u64 = rest
                            .split_whitespace()
                            .next()
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let headers_only = rest.to_ascii_uppercase().contains("HEADER.FIELDS");
                        state.lock().unwrap().fetch_commands.push(rest.to_string());
                        let data: Option<Vec<u8>> = {
                            let st = state.lock().unwrap();
                            st.mails.iter().find(|m| m.uid == uid).map(|m| {
                                if headers_only {
                                    match m.raw.windows(4).position(|w| w == b"\r\n\r\n".as_slice())
                                    {
                                        Some(pos) => m.raw[..pos + 4].to_vec(),
                                        None => m.raw.clone(),
                                    }
                                } else {
                                    m.raw.clone()
                                }
                            })
                        };
                        if let Some(bytes) = data {
                            reply.extend_from_slice(
                                format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n", bytes.len())
                                    .as_bytes(),
                            );
                            reply.extend_from_slice(&bytes);
                            reply.extend_from_slice(b")\r\n");
                        }
                        reply.extend_from_slice(format!("{tag} OK FETCH completed\r\n").as_bytes());
                    }
                    _ => {
                        reply.extend_from_slice(
                            format!("{tag} BAD unknown UID subcommand\r\n").as_bytes(),
                        );
                    }
                }
            }
            "LOGOUT" => {
                quit = true;
                state.lock().unwrap().logout_count += 1;
                reply.extend_from_slice(b"* BYE mock logging out\r\n");
                reply.extend_from_slice(format!("{tag} OK LOGOUT completed\r\n").as_bytes());
            }
            _ => {
                reply.extend_from_slice(format!("{tag} BAD unknown command\r\n").as_bytes());
            }
        }

        if writer.write_all(&reply).is_err() {
            break;
        }
        let _ = writer.flush();
        if quit {
            break;
        }
    }
}

fn start_imap(state: Arc<Mutex<ImapState>>) -> LoopServer {
    LoopServer::spawn(move |stream| imap_handler(stream, Arc::clone(&state)))
}

// ---------------------------------------------------------------------------
// Raw message builders
// ---------------------------------------------------------------------------

fn mail_headers(
    from: &str,
    subject: &str,
    date: &str,
    message_id: &str,
    extra: &[(&str, &str)],
) -> String {
    let mut h = String::new();
    h.push_str(&format!("From: {from}\r\n"));
    h.push_str(&format!("To: {ADDRESS}\r\n"));
    h.push_str(&format!("Subject: {subject}\r\n"));
    h.push_str(&format!("Date: {date}\r\n"));
    h.push_str(&format!("Message-ID: {message_id}\r\n"));
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h
}

fn plain_mail(
    from: &str,
    subject: &str,
    date: &str,
    message_id: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    format!(
        "{}MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{}",
        mail_headers(from, subject, date, message_id, extra),
        body
    )
    .into_bytes()
}

/// Wrap base64 into 76-char CRLF lines (no trailing line break).
fn wrap_b64(bytes: &[u8]) -> String {
    let encoded = STANDARD.encode(bytes);
    let mut out = String::new();
    for (i, chunk) in encoded.as_bytes().chunks(76).enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
    }
    out
}

/// multipart/mixed mail with one text body part and one base64 data attachment.
fn attachment_mail(
    from: &str,
    subject: &str,
    date: &str,
    message_id: &str,
    filename: &str,
    mime: &str,
    content: &str,
) -> Vec<u8> {
    let b64 = wrap_b64(content.as_bytes());
    format!(
        "{}MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"bfmix\"\r\n\r\n\
         --bfmix\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         \r\n\
         99 正文不应被解析\r\n\
         --bfmix\r\n\
         Content-Type: {mime}; charset=utf-8; name=\"{filename}\"\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {b64}\r\n\
         --bfmix--\r\n",
        mail_headers(from, subject, date, message_id, &[])
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Test 1: settings, status, credentials and validation
// ---------------------------------------------------------------------------

#[test]
fn settings_status_credentials_and_validation() {
    let dir = temp_dir("settings");
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();
    let today = Local::now().format("%Y-%m-%d").to_string();

    // Fresh state: nothing configured, no stored secret, no sync possible.
    let st = status(&conn, &dir).unwrap();
    assert!(!st.configured);
    assert!(!st.password_set);
    assert!(!st.reminder_enabled);
    assert_eq!(st.pending_count, 0);
    assert!(st.reminder_since.is_none());
    assert!(st.reminders.is_empty());
    assert!(st.messages.is_empty());
    let err = expect_err(sync_mail(&conn, &dir), "sync before configuration");
    assert_eq!(err.code, "validation");

    // Validation failures: reject, persist nothing, and never echo the password.
    let mut bad = mail_settings(2525, 1993);
    bad.password = None;
    let err = expect_err(save_settings(&conn, &dir, bad), "missing password");
    assert_eq!(err.code, "validation");
    assert!(err.message.contains("密码"), "unexpected: {}", err.message);
    assert!(
        !secret::exists(&dir),
        "a rejected save must not write a secret"
    );

    let mut bad = mail_settings(2525, 1993);
    bad.reminder_account = "acc_missing".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "unknown reminder account");
    assert_eq!(err.code, "validation");
    assert!(
        err.message.contains("提醒默认账户"),
        "unexpected: {}",
        err.message
    );
    assert!(!err.message.contains(PASSWORD));
    assert!(!secret::exists(&dir));

    let mut bad = mail_settings(2525, 1993);
    bad.address = "not-an-email".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "invalid address");
    assert!(
        err.message.contains("邮箱地址无效"),
        "unexpected: {}",
        err.message
    );

    let mut bad = mail_settings(2525, 1993);
    bad.token = "bad token!".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "invalid token");
    assert!(err.message.contains("token"), "unexpected: {}", err.message);

    let mut bad = mail_settings(2525, 1993);
    bad.reminder_time = "25:00".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "invalid reminder time");
    assert!(
        err.message.contains("提醒时间"),
        "unexpected: {}",
        err.message
    );

    let mut bad = mail_settings(2525, 1993);
    bad.reminder_pool = "other".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "invalid reminder pool");
    assert!(
        err.message.contains("预算池"),
        "unexpected: {}",
        err.message
    );

    let mut bad = mail_settings(2525, 1993);
    bad.smtp_security = "bogus".to_string();
    let err = expect_err(save_settings(&conn, &dir, bad), "invalid security mode");
    assert!(
        err.message.contains("安全方式"),
        "unexpected: {}",
        err.message
    );

    let bad = mail_settings(0, 1993);
    let err = expect_err(save_settings(&conn, &dir, bad), "zero SMTP port");
    assert!(err.message.contains("端口"), "unexpected: {}", err.message);

    assert!(
        !secret::exists(&dir),
        "no failed validation may store a password"
    );

    // Valid save: empty login falls back to the address, senders normalize, HH:MM is
    // canonicalized, and enabling the reminder records `reminderSince = today`.
    let mut first = mail_settings(2525, 1993);
    first.reminder_time = "7:05".to_string();
    first.allowed_senders = format!("Friend <{FRIEND}>; other@example.com, {FRIEND}");
    first.token = "tok_1".to_string();
    let st = save_settings(&conn, &dir, first).unwrap();
    assert!(st.configured);
    assert!(st.password_set);
    assert_eq!(st.address, ADDRESS);
    assert_eq!(
        st.login, ADDRESS,
        "empty login must fall back to the address"
    );
    assert_eq!(st.smtp_host, "127.0.0.1");
    assert_eq!(st.smtp_port, 2525);
    assert_eq!(st.smtp_security, "none");
    assert_eq!(st.imap_host, "127.0.0.1");
    assert_eq!(st.imap_port, 1993);
    assert_eq!(st.imap_security, "none");
    assert_eq!(
        st.allowed_senders, "friend@example.com, other@example.com",
        "allowed senders must be normalized and de-duplicated"
    );
    assert_eq!(st.token, "tok_1");
    assert!(st.reminder_enabled);
    assert_eq!(st.reminder_time, "07:05");
    assert_eq!(st.reminder_account, "acc_daily");
    assert_eq!(st.reminder_pool, "recurring");
    assert_eq!(st.reminder_tag, "餐饮");
    assert!(st.reminder_catchup);
    assert!(!st.background_installed);
    assert_eq!(st.reminder_since.as_deref(), Some(today.as_str()));
    assert_eq!(st.pending_count, 0);

    // `status` is serialized to the frontend: it must not carry the password anywhere,
    // and the secret must be stored only in the DPAPI file.
    let json = serde_json::to_string(&st).unwrap();
    assert!(!json.contains(PASSWORD), "status leaked the raw password");
    assert!(!json.contains("w0rd"), "status leaked password material");
    assert!(
        !json.contains("mail_secret"),
        "status leaked the secret path"
    );
    let value = serde_json::to_value(&st).unwrap();
    assert!(value.get("password").is_none());
    assert_eq!(
        secret::load_password(&dir).unwrap().as_deref(),
        Some(PASSWORD)
    );
    assert!(secret::exists(&dir));

    // Re-saving with an empty or omitted password keeps the old secret; reminderSince
    // stays put while the reminder remains enabled.
    for blank in [Some(String::new()), None] {
        let mut again = mail_settings(2525, 1993);
        again.password = blank;
        again.reminder_time = "00:00".to_string();
        again.reminder_tag = "日常".to_string();
        again.token = String::new();
        let st = save_settings(&conn, &dir, again).unwrap();
        assert!(st.configured);
        assert!(st.password_set);
        assert_eq!(st.reminder_time, "00:00");
        assert_eq!(st.reminder_tag, "日常");
        assert_eq!(st.reminder_since.as_deref(), Some(today.as_str()));
        assert_eq!(
            secret::load_password(&dir).unwrap().as_deref(),
            Some(PASSWORD)
        );
        assert!(!serde_json::to_string(&st).unwrap().contains("w0rd"));
    }

    // An empty default account is allowed when an active account exists; disabling keeps
    // the marker, and re-enabling resets reminderSince to today.
    db::set_setting(&conn, "mail_reminder_since", "2020-01-01").unwrap();
    let mut off = mail_settings(2525, 1993);
    off.password = None;
    off.reminder_enabled = false;
    off.reminder_account = String::new();
    off.reminder_time = "00:00".to_string();
    off.reminder_tag = "日常".to_string();
    let st = save_settings(&conn, &dir, off).unwrap();
    assert!(!st.reminder_enabled);
    assert_eq!(st.reminder_account, "");
    assert_eq!(
        st.reminder_since.as_deref(),
        Some("2020-01-01"),
        "disabling the reminder must not rewrite reminderSince"
    );

    let mut on = mail_settings(2525, 1993);
    on.password = None;
    on.reminder_enabled = true;
    on.reminder_account = String::new();
    on.reminder_time = "00:00".to_string();
    on.reminder_tag = "日常".to_string();
    let st = save_settings(&conn, &dir, on).unwrap();
    assert!(st.reminder_enabled);
    assert_eq!(st.reminder_account, "");
    assert_eq!(
        st.reminder_since.as_deref(),
        Some(today.as_str()),
        "re-enabling the reminder must reset reminderSince to today"
    );
}

// ---------------------------------------------------------------------------
// Test 2: full sync flow against a mock IMAP server
// ---------------------------------------------------------------------------

#[test]
fn sync_mail_full_flow_with_mock_imap() {
    let dir = temp_dir("sync");
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();

    let friend_from = format!("Friend <{FRIEND}>");
    let stranger_from = format!("Stranger <{STRANGER}>");

    let reply_subject =
        "Re: [BF1:tok1] spot | date=2026-12-21 | account=日常卡 | pool=recurring | tag=餐饮";
    let csv_subject = "[BF1:tok1] spot | date=2026-12-21 | account=日常卡 | pool=recurring";
    let json_subject = "[BF1:tok1] spot | date=2026-12-20 | account=日常卡 | pool=recurring";
    let invalid_subject = "[BF1:tok1] spot | ammount=35";

    let csv = "kind,金额,标题,备注,标签,日期\r\n\
               spot,52.5,晚饭,超市,餐饮,2026-12-21\r\n\
               income,1000,报销,,日常,2026-12-21\r\n";
    let json = r#"[{"kind":"spot","金额":88,"标题":"打车","备注":"机场","标签":"交通","日期":"2026-12-20"}]"#;

    // UIDs intentionally do NOT line up with send times: 103 is the oldest mail, while
    // 102 (19:00) is older than 101 (20:10) and 110 (21:30) is the newest.
    let mails = vec![
        ImapMail::new(
            101,
            plain_mail(
                &friend_from,
                reply_subject,
                "Mon, 21 Dec 2026 20:10:00 +0800",
                "<m101@example.com>",
                &[],
                "35 午饭\r\n18 咖啡 | 便利店\r\n",
            ),
        ),
        ImapMail::new(
            102,
            attachment_mail(
                &friend_from,
                csv_subject,
                "Mon, 21 Dec 2026 19:00:00 +0800",
                "<m102@example.com>",
                "records.csv",
                "text/csv",
                csv,
            ),
        ),
        ImapMail::new(
            103,
            attachment_mail(
                &friend_from,
                json_subject,
                "Sun, 20 Dec 2026 09:00:00 +0800",
                "<m103@example.com>",
                "records.json",
                "application/json",
                json,
            ),
        ),
        ImapMail::new(
            104,
            plain_mail(
                &stranger_from,
                reply_subject,
                "Mon, 21 Dec 2026 12:00:00 +0800",
                "<m104@example.com>",
                &[],
                "66 陌生人\r\n",
            ),
        ),
        ImapMail::new(
            105,
            plain_mail(
                &friend_from,
                reply_subject,
                "Mon, 21 Dec 2026 12:05:00 +0800",
                "<m105@example.com>",
                &[("Auto-Submitted", "auto-reply")],
                "77 自动回复\r\n",
            ),
        ),
        ImapMail::new(
            106,
            plain_mail(
                &friend_from,
                reply_subject,
                "Mon, 21 Dec 2026 12:10:00 +0800",
                "<m106@example.com>",
                &[("X-BoxFuture", "reminder")],
                "88 自己的提醒\r\n",
            ),
        ),
        ImapMail::new(
            107,
            plain_mail(
                &friend_from,
                invalid_subject,
                "Mon, 21 Dec 2026 12:15:00 +0800",
                "<m107@example.com>",
                &[],
                "35 坏主题\r\n",
            ),
        ),
        ImapMail::new(
            108,
            plain_mail(
                &friend_from,
                "[BF1:wrong-token] spot | date=2026-12-21 | account=日常卡 | pool=recurring | tag=餐饮",
                "Mon, 21 Dec 2026 12:20:00 +0800",
                "<m108@example.com>",
                &[],
                "99 错误token\r\n",
            ),
        ),
        ImapMail::new(
            109,
            plain_mail(
                &friend_from,
                "[BF1] spot | date=2026-12-21 | account=日常卡 | pool=recurring | tag=餐饮",
                "Mon, 21 Dec 2026 12:25:00 +0800",
                "<m109@example.com>",
                &[],
                "98 缺少token\r\n",
            ),
        ),
        ImapMail::new(
            110,
            plain_mail(
                &friend_from,
                reply_subject,
                "Mon, 21 Dec 2026 21:30:00 +0800",
                "<m110@example.com>",
                &[],
                "35 午饭\r\n0 零元\r\n18 咖啡 | 便利店\r\n",
            ),
        ),
        // Allowlisted sender, but an ordinary non-[BF1] subject: must be ignored even
        // though the body would otherwise look like a valid record.
        ImapMail::new(
            112,
            plain_mail(
                &friend_from,
                "Lunch receipt",
                "Mon, 21 Dec 2026 12:30:00 +0800",
                "<m112@example.com>",
                &[],
                "35 午饭\r\n",
            ),
        ),
    ];
    let state = Arc::new(Mutex::new(ImapState {
        uidvalidity: 777,
        mails,
        ..Default::default()
    }));
    let server = start_imap(Arc::clone(&state));

    let mut cfg = mail_settings(2525, server.port);
    cfg.reminder_tag = "日常".to_string();
    cfg.token = "tok1".to_string();
    let st = save_settings(&conn, &dir, cfg).unwrap();
    assert!(st.configured);
    assert_eq!(st.token, "tok1");

    // ----- First sync: initial scan via `UID SEARCH SINCE` -----
    let res = sync_mail(&conn, &dir).unwrap();
    assert!(
        res.error.is_none(),
        "unexpected sync error: {:?}",
        res.error
    );
    assert_eq!(res.scanned, 11, "every candidate UID is scanned");
    assert_eq!(
        res.matched, 5,
        "only allowlisted [BF1] mails with the right token count as matched"
    );
    assert_eq!(res.messages.len(), 5);
    assert_eq!(res.items.len(), 7);

    // Per-message outcome, in UID order.
    assert_eq!(res.messages[0].status, "ok");
    assert_eq!(res.messages[0].item_count, 2);
    assert!(res.messages[0].error.is_none());
    assert_eq!(res.messages[0].subject, reply_subject);
    assert_eq!(res.messages[1].status, "ok");
    assert_eq!(res.messages[1].item_count, 2);
    assert_eq!(res.messages[1].subject, csv_subject);
    assert_eq!(res.messages[2].status, "ok");
    assert_eq!(res.messages[2].item_count, 1);
    assert_eq!(res.messages[2].subject, json_subject);
    assert_eq!(res.messages[3].status, "error");
    assert_eq!(res.messages[3].item_count, 0);
    assert_eq!(res.messages[3].subject, invalid_subject);
    let err = res.messages[3].error.as_deref().unwrap_or("");
    assert!(err.starts_with("主题无效："), "unexpected error: {err}");
    assert!(err.contains("ammount"), "unexpected error: {err}");
    assert_eq!(res.messages[4].status, "partial");
    assert_eq!(res.messages[4].item_count, 2);
    let err = res.messages[4].error.as_deref().unwrap_or("");
    assert!(err.contains("正文第 2 行"), "unexpected error: {err}");
    assert!(err.contains("金额"), "unexpected error: {err}");

    // Pending items: ordered by send time, not by UID; payloads mapped to IDs/cents.
    let got: Vec<(String, String, String, i64, String, String)> = res
        .items
        .iter()
        .map(|it| {
            (
                it.payload["title"].as_str().unwrap_or("").to_string(),
                it.kind.clone(),
                it.tag.clone(),
                it.payload["amount"].as_i64().unwrap_or(i64::MIN),
                it.payload["accrualDate"]
                    .as_str()
                    .or_else(|| it.payload["date"].as_str())
                    .unwrap_or("")
                    .to_string(),
                it.payload["pool"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    let expected: Vec<(String, String, String, i64, String, String)> = vec![
        ("打车", "spot", "交通", 8800, "2026-12-20", "recurring"),
        ("晚饭", "spot", "餐饮", 5250, "2026-12-21", "recurring"),
        ("报销", "income", "日常", 100000, "2026-12-21", "recurring"),
        ("午饭", "spot", "餐饮", 3500, "2026-12-21", "recurring"),
        ("咖啡", "spot", "餐饮", 1800, "2026-12-21", "recurring"),
        ("午饭", "spot", "餐饮", 3500, "2026-12-21", "recurring"),
        ("咖啡", "spot", "餐饮", 1800, "2026-12-21", "recurring"),
    ]
    .into_iter()
    .map(|(a, b, c, d, e, f)| {
        (
            a.to_string(),
            b.to_string(),
            c.to_string(),
            d,
            e.to_string(),
            f.to_string(),
        )
    })
    .collect();
    assert_eq!(
        got, expected,
        "items must be ordered by mail send time (UID order differs)"
    );

    for it in &res.items {
        assert_eq!(it.payload["accountId"], "acc_daily");
        if it.kind == "spot" {
            // Spot payloads carry the DWIM auto-tag marker; income payloads have no tag field.
            assert_eq!(it.payload["tag"], "auto");
        } else {
            assert_eq!(it.kind, "income");
            assert!(it.payload.get("tag").is_none());
        }
        assert!(it.id.starts_with("mail-"), "unexpected item id: {}", it.id);
        assert!(it.sent_at.is_some(), "sent_at should be recorded");
    }
    let times: Vec<&str> = res
        .items
        .iter()
        .map(|i| i.sent_at.as_deref().unwrap_or(""))
        .collect();
    assert!(
        times.windows(2).all(|w| w[0] <= w[1]),
        "items must be sorted by send time: {times:?}"
    );
    assert!(
        times[0] < times[3],
        "the UID-103 mail (Dec 20) must sort before the UID-101 mail (Dec 21): {times:?}"
    );
    // Detail fields from the different payload shapes.
    assert_eq!(res.items[0].payload["note"], "机场");
    assert_eq!(res.items[1].payload["note"], "超市");
    assert_eq!(res.items[1].payload["budgetMonth"], "2026-12");
    assert_eq!(res.items[2].payload["incomeKind"], "regular");
    assert_eq!(res.items[2].payload["date"], "2026-12-21");
    assert_eq!(res.items[4].payload["note"], "便利店");

    // Status view mirrors the sync state.
    let st = status(&conn, &dir).unwrap();
    assert_eq!(st.pending_count, 7);
    assert_eq!(st.messages.len(), 5);
    assert!(st.last_sync_at.is_some());
    assert!(st.last_sync_error.is_none());
    assert!(
        st.messages.iter().all(|m| m.from_addr == FRIEND),
        "ignored mails must not be stored"
    );
    assert!(st.messages.iter().any(|m| m.status == "error"
        && m.error
            .as_deref()
            .is_some_and(|e| e.starts_with("主题无效："))));
    assert!(st.messages.iter().any(|m| m.status == "partial"));

    // IMAP protocol assertions for the first sync.
    {
        let cap = state.lock().unwrap();
        assert!(cap.login_ok, "IMAP LOGIN should succeed");
        assert_eq!(cap.login_attempts, 1);
        assert!(cap.id_received, "RFC 2971 ID must be sent when advertised");
        assert!(
            cap.id_before_select,
            "ID must arrive before SELECT (Unsafe Login otherwise)"
        );
        assert_eq!(cap.unsafe_login_rejections, 0);
        assert_eq!(cap.select_count, 1);
        assert_eq!(cap.search_commands.len(), 1);
        assert!(
            cap.search_commands[0].starts_with("SINCE "),
            "initial sync must use UID SEARCH SINCE: {:?}",
            cap.search_commands
        );
        let full: Vec<String> = cap
            .fetch_commands
            .iter()
            .filter(|c| c.contains("BODY.PEEK[]"))
            .map(|c| c.split_whitespace().next().unwrap().to_string())
            .collect();
        assert_eq!(
            full,
            vec!["101", "102", "103", "110"],
            "only matched mails with parseable subjects get a full fetch"
        );
        let header_fetches = cap
            .fetch_commands
            .iter()
            .filter(|c| c.contains("BODY.PEEK[HEADER.FIELDS"))
            .count();
        assert_eq!(
            header_fetches, 11,
            "headers are fetched for every candidate before filtering"
        );
    }

    // ----- Idempotency: a second sync without ack returns the pending items only -----
    let res2 = sync_mail(&conn, &dir).unwrap();
    assert!(res2.error.is_none());
    assert_eq!(res2.scanned, 0);
    assert_eq!(res2.matched, 0);
    assert!(res2.messages.is_empty());
    assert_eq!(
        res2.items.len(),
        7,
        "unacked pending items are returned again"
    );
    {
        let cap = state.lock().unwrap();
        assert_eq!(
            cap.search_commands.len(),
            1,
            "an unchanged mailbox must not trigger another search"
        );
        assert_eq!(
            cap.fetch_commands.len(),
            15,
            "no extra fetches on a no-op sync (11 headers + 4 full)"
        );
    }
    assert_eq!(
        status(&conn, &dir).unwrap().messages.len(),
        5,
        "no duplicate message rows"
    );

    // ----- Ack clears the pending buffer; acked items never come back -----
    let ids: Vec<String> = res2.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(ack_items(&conn, &ids).unwrap(), 7);
    assert!(pending_items(&conn).unwrap().is_empty());
    assert_eq!(
        ack_items(&conn, &ids).unwrap(),
        0,
        "acking twice is a no-op"
    );
    assert_eq!(status(&conn, &dir).unwrap().pending_count, 0);

    let res3 = sync_mail(&conn, &dir).unwrap();
    assert!(res3.error.is_none());
    assert!(res3.items.is_empty(), "acked items must not come back");
    assert_eq!(res3.scanned, 0);
    assert_eq!(res3.matched, 0);

    // ----- Incremental sync: a new higher-UID mail arrives -----
    state.lock().unwrap().mails.push(ImapMail::new(
        113,
        plain_mail(
            &friend_from,
            "[BF1:tok1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=餐饮",
            "Tue, 22 Dec 2026 08:00:00 +0800",
            "<m113@example.com>",
            &[],
            "9 早餐\r\n",
        ),
    ));
    let res4 = sync_mail(&conn, &dir).unwrap();
    assert!(res4.error.is_none());
    assert_eq!(
        res4.scanned, 1,
        "incremental sync must only scan the new UID"
    );
    assert_eq!(res4.matched, 1);
    assert_eq!(res4.messages.len(), 1);
    assert_eq!(res4.messages[0].status, "ok");
    assert_eq!(res4.messages[0].item_count, 1);
    assert_eq!(res4.items.len(), 1);
    assert_eq!(res4.items[0].payload["title"], "早餐");
    assert_eq!(res4.items[0].payload["amount"], 900);
    assert_eq!(res4.items[0].payload["accrualDate"], "2026-12-22");
    {
        let cap = state.lock().unwrap();
        assert_eq!(
            cap.search_commands.last().map(String::as_str),
            Some("UID 113:*"),
            "incremental sync must use UID SEARCH UID n:*"
        );
        let full: Vec<String> = cap
            .fetch_commands
            .iter()
            .filter(|c| c.contains("BODY.PEEK[]"))
            .map(|c| c.split_whitespace().next().unwrap().to_string())
            .collect();
        assert_eq!(full, vec!["101", "102", "103", "110", "113"]);
        assert_eq!(
            cap.fetch_commands
                .iter()
                .filter(|c| c.contains("BODY.PEEK[HEADER.FIELDS"))
                .count(),
            12
        );
    }
    let st = status(&conn, &dir).unwrap();
    assert_eq!(st.pending_count, 1);
    assert_eq!(st.messages.len(), 6);

    // ----- UIDVALIDITY change: full re-scan, but Message-ID de-dupe prevents duplicates -----
    state.lock().unwrap().uidvalidity = 778;
    let res5 = sync_mail(&conn, &dir).unwrap();
    assert!(res5.error.is_none());
    assert_eq!(
        res5.scanned, 12,
        "UIDVALIDITY change re-scans all candidates"
    );
    assert_eq!(
        res5.matched, 0,
        "already-stored messages must not be matched again"
    );
    assert!(res5.messages.is_empty());
    assert_eq!(
        res5.items.len(),
        1,
        "only the still-pending item is returned"
    );
    assert_eq!(res5.items[0].payload["title"], "早餐");
    {
        let cap = state.lock().unwrap();
        assert!(
            cap.search_commands
                .last()
                .is_some_and(|c| c.starts_with("SINCE ")),
            "UIDVALIDITY change must re-run UID SEARCH SINCE: {:?}",
            cap.search_commands
        );
        assert_eq!(
            cap.fetch_commands
                .iter()
                .filter(|c| c.contains("BODY.PEEK[]"))
                .count(),
            5,
            "stored messages are skipped before the full fetch"
        );
    }
    let st = status(&conn, &dir).unwrap();
    assert_eq!(
        st.messages.len(),
        6,
        "re-scan must not duplicate message rows"
    );
    assert_eq!(st.pending_count, 1);

    // Final ack clears the buffer.
    let last_ids: Vec<String> = res5.items.iter().map(|i| i.id.clone()).collect();
    assert_eq!(ack_items(&conn, &last_ids).unwrap(), 1);
    assert_eq!(status(&conn, &dir).unwrap().pending_count, 0);
    assert!(pending_items(&conn).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Test 3: reminder tick end-to-end (mock SMTP)
// ---------------------------------------------------------------------------

#[test]
fn reminder_tick_sends_reply_ready_mail_once() {
    let dir = temp_dir("reminder");
    let (smtp, smtp_state) = start_smtp(0);
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();

    let mut cfg = mail_settings(smtp.port, 1993);
    cfg.reminder_tag = "餐饮".to_string();
    let st = save_settings(&conn, &dir, cfg).unwrap();
    let saved_today = Local::now().format("%Y-%m-%d").to_string();
    assert_eq!(st.reminder_since.as_deref(), Some(saved_today.as_str()));
    assert!(st.reminder_enabled);

    let before = Local::now().date_naive();
    let outcome = run_reminder_tick(&conn, &dir).unwrap();
    let after = Local::now().date_naive();
    let (today, kind, message_id) = match outcome {
        TickOutcome::Sent {
            date,
            kind,
            message_id,
        } => (date, kind, message_id),
        other => panic!("expected a sent reminder for today, got {other:?}"),
    };
    assert_eq!(kind, "today");
    assert!(
        today == before.format("%Y-%m-%d").to_string()
            || today == after.format("%Y-%m-%d").to_string(),
        "reminder date {today} should be the current local date"
    );
    assert!(
        message_id.starts_with('<') && message_id.ends_with("@boxfuture.local>"),
        "unexpected Message-ID: {message_id}"
    );

    // Exactly one mail reached the mock SMTP server.
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.connections, 1);
        assert_eq!(cap.data.len(), 1, "one reminder tick must send one mail");
        assert!(
            cap.commands
                .iter()
                .any(|c| c == "MAIL FROM:<me@example.com>"),
            "commands: {:?}",
            cap.commands
        );
        assert!(
            cap.commands.iter().any(|c| c == "RCPT TO:<me@example.com>"),
            "commands: {:?}",
            cap.commands
        );
        assert!(cap.commands.iter().any(|c| c == "DATA"));
    }

    // The reminder row is marked sent with no error.
    let row: (String, String, i64, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT status, kind, attempts, sent_at, error FROM mail_reminder WHERE remind_date=?",
            [today.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(row.0, "sent");
    assert_eq!(row.1, "today");
    assert_eq!(row.2, 1);
    assert!(row.3.is_some(), "sent_at should be recorded");
    assert!(row.4.is_none(), "error should be cleared: {:?}", row.4);

    // The captured mail is a reply-able [BF1] reminder.
    let raw = captured_mail(&smtp_state, 0);
    let mail = mime::parse_message(&raw).unwrap();
    let expected_subject =
        format!("[BF1] spot | date={today} | account=日常卡 | pool=recurring | tag=餐饮");
    assert_eq!(mail.headers.subject, expected_subject);
    assert_eq!(mail.headers.from_addr, ADDRESS);
    assert_eq!(
        mail.headers.headers.get("x-boxfuture").map(String::as_str),
        Some("reminder")
    );
    assert_eq!(
        mail.headers
            .headers
            .get("x-boxfuture-reminder-date")
            .map(String::as_str),
        Some(today.as_str())
    );
    assert!(!mail.headers.auto_submitted);
    let body = mail.body_text.clone().expect("reminder body should decode");
    assert!(
        body.starts_with("---- 请把回复写在上方 ----\n"),
        "unexpected reminder body: {body}"
    );
    let sep = body.find("---- 请把回复写在上方 ----").unwrap();
    let example = body
        .find("35 午饭\n18 咖啡 | 便利店")
        .expect("reply example lines should be present");
    assert!(
        example > sep,
        "reply examples must come after the separator"
    );

    // Subject parses back into the right defaults (date = reminded date, no token).
    let subject = parse_subject(&mail.headers.subject).unwrap();
    assert_eq!(subject.kind, "spot");
    assert_eq!(subject.token, None);
    assert_eq!(subject.tag.as_deref(), Some("餐饮"));
    assert_eq!(
        subject.fields.get("date").map(String::as_str),
        Some(today.as_str())
    );
    assert_eq!(
        subject.fields.get("account").map(String::as_str),
        Some("日常卡")
    );
    assert_eq!(
        subject.fields.get("pool").map(String::as_str),
        Some("recurring")
    );

    // The untouched template alone must not stage any record.
    let untouched = parse_payload(&subject, &today, Some(&body), &mail.attachments);
    assert!(
        untouched.records.is_empty(),
        "the reminder template must not parse into records"
    );
    assert_eq!(untouched.errors.len(), 1);
    assert!(
        untouched.errors[0].starts_with("没有识别到记录"),
        "unexpected: {:?}",
        untouched.errors
    );

    // Replying above the separator yields correctly mapped records.
    let reply_body = format!("35 午饭\n18 咖啡 | 便利店\n{body}");
    let parsed = parse_payload(&subject, &today, Some(&reply_body), &mail.attachments);
    assert!(
        parsed.errors.is_empty(),
        "unexpected errors: {:?}",
        parsed.errors
    );
    assert_eq!(parsed.records.len(), 2);
    let mapped = map_records(&conn, &parsed.records);
    assert!(
        mapped.errors.is_empty(),
        "unexpected map errors: {:?}",
        mapped.errors
    );
    assert_eq!(mapped.items.len(), 2);
    assert_eq!(mapped.items[0].kind, "spot");
    assert_eq!(mapped.items[0].tag, "餐饮");
    assert_eq!(mapped.items[0].payload["accountId"], "acc_daily");
    assert_eq!(mapped.items[0].payload["amount"], 3500);
    assert_eq!(mapped.items[0].payload["accrualDate"], today.as_str());
    assert_eq!(mapped.items[0].payload["pool"], "recurring");
    assert_eq!(mapped.items[0].payload["title"], "午饭");
    assert_eq!(mapped.items[1].payload["amount"], 1800);
    assert_eq!(mapped.items[1].payload["title"], "咖啡");
    assert_eq!(mapped.items[1].payload["note"], "便利店");
    assert_eq!(mapped.items[1].payload["accrualDate"], today.as_str());

    // A second tick never re-sends a reminder that was already sent.
    let second = run_reminder_tick(&conn, &dir).unwrap();
    assert_eq!(second, TickOutcome::NoTarget);
    assert_eq!(
        smtp_state.lock().unwrap().data.len(),
        1,
        "must not send a duplicate reminder"
    );
    let st = status(&conn, &dir).unwrap();
    assert_eq!(
        st.pending_count, 0,
        "reminder mails must not stage pending items"
    );
    assert!(
        st.messages.is_empty(),
        "reminder mails are not inbound sync messages"
    );
    assert_eq!(st.reminders.len(), 1);
    assert_eq!(st.reminders[0].date, today);
    assert_eq!(st.reminders[0].status, "sent");
    assert_eq!(st.reminders[0].attempts, 1);
    assert!(st.reminders[0].error.is_none());
}

// ---------------------------------------------------------------------------
// Test 4: a real record for today (or a disabled reminder) suppresses the tick
// ---------------------------------------------------------------------------

#[test]
fn reminder_is_skipped_when_today_already_has_a_real_record_or_is_disabled() {
    let dir = temp_dir("reminder-skip");
    let (smtp, smtp_state) = start_smtp(0);
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();

    let mut cfg = mail_settings(smtp.port, 1993);
    cfg.reminder_tag = "餐饮".to_string();
    save_settings(&conn, &dir, cfg).unwrap();

    // Insert real spot events for today (and tomorrow, to keep the test stable if it runs
    // right across midnight and the tick lands on the next local date).
    let now = Local::now();
    let today = now.date_naive();
    for d in [today, today + ChronoDuration::days(1)] {
        let date = d.format("%Y-%m-%d").to_string();
        let month = month_of(&date);
        let id = format!("manual-{date}");
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,status,created_at)
             VALUES (?1,'spot','expense',?2,?3,'normal','2026-12-22T00:00:00')",
            [id.as_str(), date.as_str(), month.as_str()],
        )
        .unwrap();
    }

    let outcome = run_reminder_tick(&conn, &dir).unwrap();
    assert_eq!(
        outcome,
        TickOutcome::NoTarget,
        "a day that already has a real ledger record must not get a reminder"
    );
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(
            cap.connections, 0,
            "no SMTP connection for a suppressed reminder"
        );
        assert!(cap.data.is_empty());
    }
    let reminders: i64 = conn
        .query_row("SELECT COUNT(*) FROM mail_reminder", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        reminders, 0,
        "no reminder row is created when there is no target"
    );

    // With the reminder switched off, the tick is a no-op even without any record.
    let mut off = mail_settings(smtp.port, 1993);
    off.password = None;
    off.reminder_enabled = false;
    off.reminder_tag = "餐饮".to_string();
    let st = save_settings(&conn, &dir, off).unwrap();
    assert!(!st.reminder_enabled);
    let outcome = run_reminder_tick(&conn, &dir).unwrap();
    assert_eq!(outcome, TickOutcome::Disabled);
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(
            cap.connections, 0,
            "a disabled reminder must not connect to SMTP"
        );
        assert!(cap.data.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Test 5: SMTP failure is recorded, backoff suppresses retries, then retry succeeds
// ---------------------------------------------------------------------------

#[test]
fn reminder_failure_is_recorded_and_retried_after_backoff() {
    let dir = temp_dir("reminder-fail");
    // The first SMTP connection rejects AUTH with 535; the retry connection succeeds.
    let (smtp, smtp_state) = start_smtp(1);
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();

    let mut cfg = mail_settings(smtp.port, 1993);
    cfg.reminder_tag = "餐饮".to_string();
    save_settings(&conn, &dir, cfg).unwrap();

    let outcome = run_reminder_tick(&conn, &dir).unwrap();
    let (date, kind, error) = match outcome {
        TickOutcome::Failed { date, kind, error } => (date, kind, error),
        other => panic!("expected a failed reminder, got {other:?}"),
    };
    assert_eq!(kind, "today");
    assert!(
        error.contains("认证失败") || error.contains("535"),
        "unexpected error: {error}"
    );
    assert!(
        !error.contains(PASSWORD),
        "error must not leak the password: {error}"
    );
    assert!(
        !error.contains("w0rd"),
        "error must not leak password material: {error}"
    );
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.connections, 1);
        assert!(cap.data.is_empty(), "a rejected AUTH must never reach DATA");
    }
    let row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error FROM mail_reminder WHERE remind_date=?",
            [date.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "failed");
    assert_eq!(row.1, 1);
    assert!(
        row.2.as_deref().is_some_and(|e| !e.is_empty()),
        "the failure error must be recorded"
    );

    // A retry before the 5-minute backoff is suppressed.
    let immediate = run_reminder_tick(&conn, &dir).unwrap();
    assert_eq!(
        immediate,
        TickOutcome::NoTarget,
        "a failed reminder must not retry immediately"
    );
    assert_eq!(
        smtp_state.lock().unwrap().connections,
        1,
        "no SMTP attempt during the backoff"
    );

    // Simulate the backoff elapsing (do not sleep 5 minutes in a test).
    let old = (Local::now() - ChronoDuration::minutes(10))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    conn.execute(
        "UPDATE mail_reminder SET last_attempt_at=? WHERE remind_date=?",
        [old.as_str(), date.as_str()],
    )
    .unwrap();

    let retry = run_reminder_tick(&conn, &dir).unwrap();
    match &retry {
        TickOutcome::Sent {
            date: d, kind: k, ..
        } => {
            assert_eq!(d, &date, "the retry must target the same date");
            assert_eq!(k, "today");
        }
        other => panic!("expected Sent after the backoff, got {other:?}"),
    }
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.connections, 2);
        assert_eq!(cap.data.len(), 1, "the retry must deliver exactly one mail");
    }
    let row: (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, attempts, error FROM mail_reminder WHERE remind_date=?",
            [date.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "sent");
    assert_eq!(row.1, 2, "the retry increments attempts");
    assert!(row.2.is_none(), "a sent row clears the error: {:?}", row.2);
    let mail = mime::parse_message(&captured_mail(&smtp_state, 0)).unwrap();
    assert_eq!(
        mail.headers.headers.get("x-boxfuture").map(String::as_str),
        Some("reminder")
    );
    assert!(
        mail.headers
            .subject
            .starts_with(&format!("[BF1] spot | date={date} |")),
        "unexpected subject: {}",
        mail.headers.subject
    );
}

// ---------------------------------------------------------------------------
// Test 6: send_test_mail (also proves an empty re-save kept the stored password)
// ---------------------------------------------------------------------------

#[test]
fn send_test_mail_is_reply_ready_and_creates_no_reminder() {
    let dir = temp_dir("testmail");
    let (smtp, smtp_state) = start_smtp(0);
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();

    // First save with a real password, then re-save with an EMPTY password field: the
    // stored secret must be kept and actually used for SMTP AUTH below.
    let mut cfg = mail_settings(smtp.port, 1993);
    cfg.token = "tok_9".to_string();
    cfg.reminder_enabled = false;
    save_settings(&conn, &dir, cfg).unwrap();
    let mut again = mail_settings(smtp.port, 1993);
    again.password = Some(String::new());
    again.token = "tok_9".to_string();
    again.reminder_enabled = false;
    let st = save_settings(&conn, &dir, again).unwrap();
    assert!(st.password_set);
    assert!(st.configured);
    let today = Local::now().format("%Y-%m-%d").to_string();

    let message_id = send_test_mail(&conn, &dir).unwrap();
    assert!(
        message_id.starts_with('<') && message_id.ends_with("@boxfuture.local>"),
        "unexpected Message-ID: {message_id}"
    );
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.connections, 1);
        assert_eq!(cap.data.len(), 1);
        assert!(cap
            .commands
            .iter()
            .any(|c| c == "MAIL FROM:<me@example.com>"));
        assert!(cap.commands.iter().any(|c| c == "RCPT TO:<me@example.com>"));
    }

    let mail = mime::parse_message(&captured_mail(&smtp_state, 0)).unwrap();
    let expected_subject =
        format!("[BF1:tok_9] spot | date={today} | account=日常卡 | pool=recurring | tag=餐饮");
    assert_eq!(mail.headers.subject, expected_subject);
    assert_eq!(
        mail.headers.headers.get("x-boxfuture").map(String::as_str),
        Some("test")
    );
    assert!(
        mail.headers
            .headers
            .get("x-boxfuture-reminder-date")
            .is_none(),
        "a test mail must not carry a reminder date"
    );
    assert!(!mail.headers.auto_submitted);
    let body = mail
        .body_text
        .clone()
        .expect("test mail body should decode");
    assert!(
        body.starts_with("---- 请把回复写在上方 ----\n"),
        "unexpected test mail body: {body}"
    );

    let subject = parse_subject(&mail.headers.subject).unwrap();
    assert_eq!(subject.kind, "spot");
    assert_eq!(subject.token.as_deref(), Some("tok_9"));
    assert_eq!(subject.tag.as_deref(), Some("餐饮"));
    assert_eq!(
        subject.fields.get("date").map(String::as_str),
        Some(today.as_str())
    );

    // The test mail is reply-able: a reply above the separator maps to a valid record.
    let parsed = parse_payload(
        &subject,
        &today,
        Some(&format!("12 测试\n{body}")),
        &mail.attachments,
    );
    assert!(parsed.errors.is_empty(), "unexpected: {:?}", parsed.errors);
    assert_eq!(parsed.records.len(), 1);
    let mapped = map_records(&conn, &parsed.records);
    assert!(mapped.errors.is_empty(), "unexpected: {:?}", mapped.errors);
    assert_eq!(mapped.items[0].payload["amount"], 1200);
    assert_eq!(mapped.items[0].payload["title"], "测试");
    assert_eq!(mapped.items[0].payload["accountId"], "acc_daily");

    // A test mail creates no reminder row and no pending inbound records.
    let reminders: i64 = conn
        .query_row("SELECT COUNT(*) FROM mail_reminder", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        reminders, 0,
        "send_test_mail must not create a reminder row"
    );
    let st = status(&conn, &dir).unwrap();
    assert!(st.reminders.is_empty());
    assert!(st.messages.is_empty());
    assert_eq!(st.pending_count, 0);
}

// ---------------------------------------------------------------------------
// Test 7: headless worker gate (`mail_background_installed`)
// ---------------------------------------------------------------------------

#[test]
fn worker_gate_controls_background_reminder_sending() {
    let dir = temp_dir("worker");
    let (smtp, smtp_state) = start_smtp(0);
    let db_path = dir.join("boxfuture.db");

    {
        let conn = db::open(&db_path).unwrap();
        db::setup_defaults(&conn).unwrap();
        let mut cfg = mail_settings(smtp.port, 1993);
        cfg.reminder_tag = "餐饮".to_string();
        save_settings(&conn, &dir, cfg).unwrap();
    }

    // Gate off (setting absent): the worker exits 0 and never connects to SMTP.
    assert_eq!(
        task::run_worker(&dir),
        0,
        "worker must exit 0 when the background switch is off"
    );
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.connections, 0, "gate off must not connect to SMTP");
        assert!(cap.data.is_empty());
    }

    // Gate on: the worker runs one reminder tick and delivers today's reminder.
    {
        let conn = db::open(&db_path).unwrap();
        db::set_setting(&conn, "mail_background_installed", "1").unwrap();
    }
    let before = Local::now().date_naive();
    assert_eq!(
        task::run_worker(&dir),
        0,
        "worker must exit 0 after a successful reminder tick"
    );
    let after = Local::now().date_naive();
    assert_eq!(
        smtp_state.lock().unwrap().data.len(),
        1,
        "gate on must send exactly one reminder"
    );

    // Inspect the reminder row written by the worker (it opens its own DB connection).
    let (remind_date, row_status, attempts): (String, String, i64) = {
        let conn = db::open(&db_path).unwrap();
        conn.query_row(
            "SELECT remind_date, status, attempts FROM mail_reminder ORDER BY remind_date DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(row_status, "sent");
    assert_eq!(attempts, 1);
    assert!(
        remind_date == before.format("%Y-%m-%d").to_string()
            || remind_date == after.format("%Y-%m-%d").to_string(),
        "worker reminder date {remind_date} should be the current local date"
    );
    let mail = mime::parse_message(&captured_mail(&smtp_state, 0)).unwrap();
    assert_eq!(
        mail.headers.subject,
        format!("[BF1] spot | date={remind_date} | account=日常卡 | pool=recurring | tag=餐饮")
    );
    assert_eq!(
        mail.headers.headers.get("x-boxfuture").map(String::as_str),
        Some("reminder")
    );

    // The worker also recorded its heartbeat / error state on the shared DB.
    {
        let conn = db::open(&db_path).unwrap();
        let st = status(&conn, &dir).unwrap();
        assert!(
            st.last_worker_at.is_some(),
            "worker must record its heartbeat"
        );
        assert!(
            st.last_worker_error.is_none(),
            "successful worker must clear last_worker_error"
        );
        assert_eq!(st.pending_count, 0);
        assert!(st.background_installed);
    }

    // Gate turned off again: even if the scheduled task fires, no mail is sent.
    {
        let conn = db::open(&db_path).unwrap();
        db::set_setting(&conn, "mail_background_installed", "0").unwrap();
    }
    assert_eq!(
        task::run_worker(&dir),
        0,
        "worker must exit 0 when the background switch is off"
    );
    {
        let cap = smtp_state.lock().unwrap();
        assert_eq!(cap.data.len(), 1, "gate off must not send another mail");
        assert_eq!(cap.connections, 1, "gate off must not even connect to SMTP");
    }
}
