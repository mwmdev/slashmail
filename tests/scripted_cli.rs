//! Real-binary tests against a scripted, stateful IMAP server on loopback.
//!
//! These cover protocol boundaries GreenMail cannot exercise on demand:
//! missing capabilities, changing UIDVALIDITY, injected failures, and
//! malformed STATUS/QUOTA data. Every test runs the compiled CLI.

use native_tls::{Identity, TlsAcceptor};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Clone)]
struct Message {
    uid: u32,
    raw: Vec<u8>,
    deleted: bool,
    seen: bool,
    flagged: bool,
    answered: bool,
    /// Gmail `X-GM-MSGID`, shared by a message's copies in label folders.
    gmail_id: Option<u64>,
    /// INTERNALDATE as Unix seconds and its zone in minutes east of UTC;
    /// omitted from FETCH when `None`.
    arrival: Option<(i64, i64)>,
}

impl Message {
    fn gmail_id(mut self, id: u64) -> Self {
        self.gmail_id = Some(id);
        self
    }

    fn arrived(self, secs: i64) -> Self {
        self.arrived_in(secs, 0)
    }

    /// Arrival as a server in zone `zone_minutes` records it; SINCE then
    /// compares the arrival day in that zone.
    fn arrived_in(mut self, secs: i64, zone_minutes: i64) -> Self {
        self.arrival = Some((secs, zone_minutes));
        self
    }

    fn answered(mut self) -> Self {
        self.answered = true;
        self
    }
}

struct Mailbox {
    name: String,
    attributes: String,
    /// Send the LIST name as a literal instead of a quoted string.
    literal: bool,
    /// Opened by SELECT/EXAMINE but left out of LIST.
    unlisted: bool,
    /// UIDVALIDITY reported by the 1st, 2nd, ... SELECT (last value repeats).
    uid_validity: Vec<Option<u32>>,
    selects: usize,
    /// `(n, uid)`: another client expunges `uid` just before the nth open.
    vanish: Vec<(usize, u32)>,
    next_uid: u32,
    messages: Vec<Message>,
}

#[derive(Clone, Debug)]
enum AppendMode {
    /// Store message in target mailbox and reply `OK [APPENDUID <uv> <uid>] appended`.
    Normal,
    /// Store message in target mailbox and reply `OK appended` without `APPENDUID`.
    NoAppendUid,
    /// Read the literal, optionally save it, and drop the connection before tagged `OK`.
    DisconnectAfterLiteral { save_message: bool },
    /// Reply `OK [APPENDUID <uv> 1,2]` (invalid multi-UID set).
    InvalidAppendUid { save_message: bool },
    /// Reply `NO <text>` before sending `+ go ahead`.
    PreLiteralNo(String),
}

#[derive(Default)]
struct State {
    capabilities: String,
    mailboxes: Vec<Mailbox>,
    /// Raw untagged STATUS lines per mailbox; absent means `NO`.
    status: HashMap<String, String>,
    /// Raw untagged GETQUOTAROOT lines.
    quota: String,
    /// Command prefixes answered with `NO <text>`.
    fail: Vec<(String, String)>,
    /// Queued APPEND behaviors (defaults to `AppendMode::Normal` when empty).
    append_modes: VecDeque<AppendMode>,
    commands: Vec<String>,
    selected: Option<usize>,
    /// The selected mailbox was opened with EXAMINE.
    read_only: bool,
    /// Raw untagged lines appended to every UID FETCH response, as a server
    /// reporting flag changes made by other clients would.
    unsolicited_fetch: String,
    /// Text after `* OK ` in the greeting.
    greeting: String,
    /// When true, `CREATE` strips a single trailing `/` like RFC 3501 §6.3.3.
    strip_trailing_delimiter: bool,
    /// When true, `CREATE` leaves newly created mailboxes unlisted in `LIST`.
    unlisted_creates: bool,
    /// When true, `CREATE` emits non-ASCII names as quoted UTF-8 instead of literals.
    quote_utf8_list: bool,
}

impl State {
    fn new(capabilities: &str) -> Self {
        State {
            capabilities: capabilities.to_string(),
            greeting: "scripted IMAP ready".to_string(),
            ..State::default()
        }
    }

    fn mailbox(mut self, name: &str, uid_validity: &[Option<u32>], messages: &[Message]) -> Self {
        self.mailboxes.push(Mailbox {
            name: name.to_string(),
            attributes: String::new(),
            literal: false,
            unlisted: false,
            uid_validity: uid_validity.to_vec(),
            selects: 0,
            vanish: Vec::new(),
            next_uid: messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1,
            messages: messages.to_vec(),
        });
        self
    }

    /// Add an empty mailbox whose LIST name is sent as an IMAP literal.
    fn literal(mut self, name: &str) -> Self {
        self = self.mailbox(name, &[Some(1)], &[]);
        self.mailboxes.last_mut().unwrap().literal = true;
        self
    }

    fn special(mut self, name: &str, attributes: &str) -> Self {
        self = self.mailbox(name, &[Some(1)], &[]);
        self.mailboxes.last_mut().unwrap().attributes = attributes.to_string();
        self
    }

    /// Add a mailbox the server opens but does not list.
    fn unlisted(mut self, name: &str, messages: &[Message]) -> Self {
        self = self.mailbox(name, &[Some(1)], messages);
        self.mailboxes.last_mut().unwrap().unlisted = true;
        self
    }

    fn fail(mut self, prefix: &str, text: &str) -> Self {
        self.fail.push((prefix.to_string(), text.to_string()));
        self
    }

    fn append_mode(mut self, mode: AppendMode) -> Self {
        self.append_modes.push_back(mode);
        self
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.mailboxes.iter().position(|mailbox| {
            mailbox.name == name || (name.eq_ignore_ascii_case("INBOX") && mailbox.name == "INBOX")
        })
    }

    fn uids(&self, name: &str) -> Vec<u32> {
        let index = self.find(name).unwrap();
        self.mailboxes[index]
            .messages
            .iter()
            .map(|m| m.uid)
            .collect()
    }

    /// `(seen, flagged)` of one message.
    fn flags(&self, name: &str, uid: u32) -> (bool, bool) {
        let index = self.find(name).unwrap();
        let message = self.mailboxes[index]
            .messages
            .iter()
            .find(|m| m.uid == uid)
            .unwrap();
        (message.seen, message.flagged)
    }
}

fn message(uid: u32, subject: &str) -> Message {
    dated_message(
        uid,
        subject,
        &format!("Mon, 1 Apr 2026 10:00:0{} +0000", uid % 10),
    )
}

fn dated_message(uid: u32, subject: &str, date: &str) -> Message {
    Message {
        uid,
        raw: format!(
            "From: sender@example.com\r\nTo: user@example.com\r\nSubject: {subject}\r\n\
             Date: {date}\r\nMessage-ID: <{uid}@example.com>\r\n\r\n\
             Body of {subject}\r\n"
        )
        .into_bytes(),
        deleted: false,
        seen: false,
        flagged: false,
        answered: false,
        gmail_id: None,
        arrival: None,
    }
}

fn raw_message(uid: u32, raw: &[u8]) -> Message {
    Message {
        uid,
        raw: raw.to_vec(),
        deleted: false,
        seen: false,
        flagged: false,
        answered: false,
        gmail_id: None,
        arrival: None,
    }
}

struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
    /// Set once the CLI has exited, so a server that was never connected to
    /// stops waiting for a client.
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

impl Server {
    fn start(state: State) -> Server {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let stopped = Arc::clone(&stop);
        let handle = thread::spawn(move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(20)))
                        .unwrap();
                    serve_stream(stream, &shared);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    // The CLI waits for the greeting, so once it has exited
                    // no connection can still be pending.
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        });
        Server {
            port,
            state,
            stop,
            handle,
        }
    }

    fn start_tls(state: State, identity: Identity) -> Server {
        let acceptor = Arc::new(TlsAcceptor::new(identity).unwrap());
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let stopped = Arc::clone(&stop);
        let handle = thread::spawn(move || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(20)))
                        .unwrap();
                    if let Ok(tls_stream) = acceptor.accept(stream) {
                        serve_stream(tls_stream, &shared);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        });
        Server {
            port,
            state,
            stop,
            handle,
        }
    }

    /// Call after the CLI has exited: wait for the session (if any) to end
    /// and return the server state.
    fn finish(self) -> State {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.join().unwrap();
        Arc::try_unwrap(self.state).ok().unwrap().into_inner()
    }
}

fn read_command<S: Read + Write>(
    reader: &mut BufReader<S>,
    shared: &Mutex<State>,
) -> Option<Vec<u8>> {
    let mut command = Vec::new();
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        command.extend_from_slice(&line);
        let Some(length) = literal_length(&line) else {
            break;
        };
        if !line.ends_with(b"+}\r\n") {
            let pre_literal_fail = {
                let state = shared.lock();
                std::str::from_utf8(&line)
                    .ok()
                    .and_then(|s| s.split_once(' '))
                    .is_some_and(|(_, rest)| {
                        rest.to_ascii_uppercase().starts_with("APPEND ")
                            && (state
                                .fail
                                .iter()
                                .any(|(prefix, _)| rest.starts_with(prefix))
                                || matches!(
                                    state.append_modes.front(),
                                    Some(AppendMode::PreLiteralNo(_))
                                ))
                    })
            };
            if pre_literal_fail {
                break;
            }
            reader.get_mut().write_all(b"+ go ahead\r\n").ok()?;
            reader.get_mut().flush().ok()?;
        }
        let mut literal = vec![0; length];
        reader.read_exact(&mut literal).ok()?;
        command.extend_from_slice(&literal);
    }
    if command.ends_with(b"\r\n") {
        command.truncate(command.len() - 2);
    } else if command.ends_with(b"\n") {
        command.pop();
    }
    Some(command)
}

fn literal_length(line: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(line).ok()?.strip_suffix("}\r\n")?;
    let (_, digits) = text.rsplit_once('{')?;
    digits.trim_end_matches('+').parse().ok()
}

/// Parse one IMAP astring (quoted, literal, or atom) from the front of `input`.
fn take_astring(input: &str) -> (String, &str) {
    if let Some(rest) = input.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = rest.char_indices();
        while let Some((index, character)) = chars.next() {
            match character {
                '\\' => value.push(chars.next().unwrap().1),
                '"' => return (value, &rest[index + 1..]),
                other => value.push(other),
            }
        }
        panic!("unterminated quoted string: {input}");
    }
    if input.starts_with('{') {
        let close = input.find('}').unwrap();
        let length: usize = input[1..close].trim_end_matches('+').parse().unwrap();
        let body = &input[close + 3..];
        return (body[..length].to_string(), &body[length..]);
    }
    let end = input.find([' ', ')']).unwrap_or(input.len());
    (input[..end].to_string(), &input[end..])
}

fn uid_set(set: &str) -> Vec<u32> {
    set.split(',')
        .flat_map(|part| match part.split_once(':') {
            Some((start, end)) => {
                (start.parse::<u32>().unwrap()..=end.parse::<u32>().unwrap()).collect()
            }
            None => vec![part.parse::<u32>().unwrap()],
        })
        .collect()
}

fn subject_of(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .lines()
        .find_map(|line| line.strip_prefix("Subject: ").map(str::to_string))
        .unwrap_or_default()
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `(year, month, day)` of `1-Oct-2026` (SEARCH dates) or of the Date header
/// `Thu, 1 Oct 2026 10:00:00 +0000`, ignoring time and zone as SEARCH does.
fn civil_date(text: &str) -> (u32, usize, u32) {
    let fields: Vec<&str> = text
        .split(|c: char| c == '-' || c.is_whitespace())
        .filter(|field| !field.is_empty() && !field.ends_with(','))
        .collect();
    let month = MONTHS.iter().position(|m| *m == fields[1]).unwrap() + 1;
    (
        fields[2].parse().unwrap(),
        month,
        fields[0].parse().unwrap(),
    )
}

fn date_of(raw: &[u8]) -> (u32, usize, u32) {
    let header = String::from_utf8_lossy(raw);
    civil_date(
        header
            .lines()
            .find_map(|line| line.strip_prefix("Date: "))
            .unwrap(),
    )
}

const DAY: i64 = 86_400;

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// `(year, month, day, seconds into the day, weekday 0 = Sunday)` of UTC
/// `secs` (Howard Hinnant's civil_from_days).
fn civil(secs: i64) -> (i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(DAY);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        secs.rem_euclid(DAY),
        (days + 4).rem_euclid(7),
    )
}

/// IMAP INTERNALDATE (`02-Oct-2026 10:00:00 +0000`) for `secs`, written in
/// the zone `zone_minutes` east of UTC.
fn internaldate(secs: i64, zone_minutes: i64) -> String {
    let (year, month, day, time, _) = civil(secs + zone_minutes * 60);
    let sign = if zone_minutes < 0 { '-' } else { '+' };
    format!(
        "{day:02}-{}-{year} {:02}:{:02}:{:02} {sign}{:02}{:02}",
        MONTHS[(month - 1) as usize],
        time / 3600,
        time % 3600 / 60,
        time % 60,
        zone_minutes.abs() / 60,
        zone_minutes.abs() % 60
    )
}

/// RFC 2822 Date header value for `secs` since the epoch, written in the
/// zone `zone_minutes` east of UTC.
fn rfc2822(secs: i64, zone_minutes: i64) -> String {
    let (year, month, day, time, weekday) = civil(secs + zone_minutes * 60);
    let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][weekday as usize];
    let sign = if zone_minutes < 0 { '-' } else { '+' };
    format!(
        "{weekday}, {day} {} {year} {:02}:{:02}:{:02} {sign}{:02}{:02}",
        MONTHS[(month - 1) as usize],
        time / 3600,
        time % 3600 / 60,
        time % 60,
        zone_minutes.abs() / 60,
        zone_minutes.abs() % 60
    )
}

/// Parsed RFC 3501 search key subset for the scripted IMAP server.
enum SearchKey {
    And(Vec<SearchKey>),
    Or(Box<SearchKey>, Box<SearchKey>),
    All,
    Answered,
    Unanswered,
    Subject(String),
    Uid(Vec<u32>),
    Since((u32, usize, u32)),
    Header(String, String),
    Ignored,
}

fn parse_search_key(input: &str) -> (SearchKey, &str) {
    let rest = input.trim_start();
    if let Some(after_open) = rest.strip_prefix('(') {
        let mut keys = Vec::new();
        let mut cur = after_open;
        loop {
            cur = cur.trim_start();
            if let Some(after_close) = cur.strip_prefix(')') {
                return (SearchKey::And(keys), after_close);
            }
            assert!(!cur.is_empty(), "unterminated '(' in SEARCH query: {input}");
            let (key, next) = parse_search_key(cur);
            keys.push(key);
            cur = next;
        }
    }
    if let Some(after) = rest.strip_prefix("OR ") {
        let (left, after_left) = parse_search_key(after);
        let (right, after_right) = parse_search_key(after_left);
        return (SearchKey::Or(Box::new(left), Box::new(right)), after_right);
    }
    if let Some(after) = rest.strip_prefix("SUBJECT ") {
        let (value, remaining) = take_astring(after.trim_start());
        return (SearchKey::Subject(value.to_lowercase()), remaining);
    }
    if let Some(after) = rest.strip_prefix("UID ") {
        let (value, remaining) = take_astring(after.trim_start());
        return (SearchKey::Uid(uid_set(&value)), remaining);
    }
    if let Some(after) = rest.strip_prefix("SINCE ") {
        let (value, remaining) = take_astring(after.trim_start());
        return (SearchKey::Since(civil_date(&value)), remaining);
    }
    if let Some(after) = rest.strip_prefix("HEADER ") {
        let (field, after_field) = take_astring(after.trim_start());
        let (value, remaining) = take_astring(after_field.trim_start());
        return (
            SearchKey::Header(field.to_ascii_lowercase(), value.to_lowercase()),
            remaining,
        );
    }
    let (token, remaining) = take_astring(rest);
    let key = match token.as_str() {
        "ALL" => SearchKey::All,
        "ANSWERED" => SearchKey::Answered,
        "UNANSWERED" => SearchKey::Unanswered,
        _ => SearchKey::Ignored,
    };
    (key, remaining)
}

fn unfolded_headers(raw: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw);
    let header_end = text
        .find("\r\n\r\n")
        .or_else(|| text.find("\n\n"))
        .unwrap_or(text.len());
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text[..header_end].lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, val)) = headers.last_mut() {
                val.push(' ');
                val.push_str(line.trim());
            }
        } else if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), val.trim().to_lowercase()));
        }
    }
    headers
}

fn message_matches(m: &Message, key: &SearchKey) -> bool {
    match key {
        SearchKey::And(keys) => keys.iter().all(|k| message_matches(m, k)),
        SearchKey::Or(left, right) => message_matches(m, left) || message_matches(m, right),
        SearchKey::All | SearchKey::Ignored => true,
        SearchKey::Answered => m.answered,
        SearchKey::Unanswered => !m.answered,
        SearchKey::Subject(s) => subject_of(&m.raw).to_lowercase().contains(s),
        SearchKey::Uid(set) => set.contains(&m.uid),
        SearchKey::Since(since) => {
            let day = match m.arrival {
                Some((secs, zone_minutes)) => {
                    let (year, month, day, _, _) = civil(secs + zone_minutes * 60);
                    (year as u32, month as usize, day as u32)
                }
                None => date_of(&m.raw),
            };
            day >= *since
        }
        SearchKey::Header(field, value) => unfolded_headers(&m.raw)
            .iter()
            .any(|(name, val)| name == field && val.contains(value)),
    }
}

/// UIDs of `messages` matching `query`. SINCE compares the arrival day, or
/// the Date header's day for messages without an arrival time.
fn matching_uids(messages: &[Message], query: &str) -> Vec<u32> {
    let mut rest = query.strip_prefix("CHARSET UTF-8 ").unwrap_or(query);
    let mut keys = Vec::new();
    while !rest.trim_start().is_empty() {
        let (key, next) = parse_search_key(rest);
        keys.push(key);
        rest = next;
    }
    let root = SearchKey::And(keys);
    messages
        .iter()
        .filter(|m| message_matches(m, &root))
        .map(|m| m.uid)
        .collect()
}

fn serve_stream<S: Read + Write>(stream: S, shared: &Mutex<State>) {
    {
        let mut state = shared.lock();
        state.selected = None;
        state.read_only = false;
    }
    let mut reader = BufReader::new(stream);
    let greeting = format!("* OK {}\r\n", shared.lock().greeting);
    if reader.get_mut().write_all(greeting.as_bytes()).is_err() {
        return;
    }
    let _ = reader.get_mut().flush();

    while let Some(raw) = read_command(&mut reader, shared) {
        let first_line_end = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .unwrap_or(raw.len());
        let first_line = String::from_utf8_lossy(&raw[..first_line_end]).into_owned();
        let (first_tag, first_rest) = first_line.split_once(' ').unwrap();
        let first_verb = first_rest.split(' ').next().unwrap().to_ascii_uppercase();

        if first_verb == "APPEND" {
            let mut state = shared.lock();
            state.commands.push(first_rest.to_string());
            if let Some((_, text)) = state
                .fail
                .iter()
                .find(|(prefix, _)| first_rest.starts_with(prefix))
            {
                let reply = format!("{first_tag} NO {text}\r\n");
                drop(state);
                let _ = reader.get_mut().write_all(reply.as_bytes());
                let _ = reader.get_mut().flush();
                continue;
            }

            let mode = state.append_modes.pop_front().unwrap_or(AppendMode::Normal);
            if let AppendMode::PreLiteralNo(text) = mode {
                let reply = format!("{first_tag} NO {text}\r\n");
                drop(state);
                let _ = reader.get_mut().write_all(reply.as_bytes());
                let _ = reader.get_mut().flush();
                continue;
            }

            let (mailbox_name, _) = take_astring(&first_rest[7..]);
            let body = if first_line_end + 2 <= raw.len() {
                raw[first_line_end + 2..].to_vec()
            } else {
                Vec::new()
            };

            let reply = match state.find(&mailbox_name) {
                None => format!("{first_tag} NO [TRYCREATE] no such mailbox\r\n"),
                Some(index) => {
                    let uid = state.mailboxes[index].next_uid;
                    let validity = state.mailboxes[index]
                        .uid_validity
                        .last()
                        .copied()
                        .flatten()
                        .unwrap_or(1);
                    let save_message = match &mode {
                        AppendMode::Normal | AppendMode::NoAppendUid => true,
                        AppendMode::DisconnectAfterLiteral { save_message }
                        | AppendMode::InvalidAppendUid { save_message } => *save_message,
                        AppendMode::PreLiteralNo(_) => unreachable!(),
                    };
                    if save_message {
                        state.mailboxes[index].next_uid += 1;
                        state.mailboxes[index]
                            .messages
                            .push(raw_message(uid, &body));
                    }
                    match mode {
                        AppendMode::Normal => {
                            format!("{first_tag} OK [APPENDUID {validity} {uid}] appended\r\n")
                        }
                        AppendMode::NoAppendUid => format!("{first_tag} OK appended\r\n"),
                        AppendMode::InvalidAppendUid { .. } => {
                            format!("{first_tag} OK [APPENDUID {validity} 1,2] appended\r\n")
                        }
                        AppendMode::DisconnectAfterLiteral { .. } => {
                            drop(state);
                            return;
                        }
                        AppendMode::PreLiteralNo(_) => unreachable!(),
                    }
                }
            };
            drop(state);
            let _ = reader.get_mut().write_all(reply.as_bytes());
            let _ = reader.get_mut().flush();
            continue;
        }

        let command = String::from_utf8(raw).unwrap();
        let (tag, rest) = command.split_once(' ').unwrap();
        let mut state = shared.lock();
        state.commands.push(rest.to_string());

        if let Some((_, text)) = state
            .fail
            .iter()
            .find(|(prefix, _)| rest.starts_with(prefix))
        {
            let reply = format!("{tag} NO {text}\r\n");
            drop(state);
            let _ = reader.get_mut().write_all(reply.as_bytes());
            let _ = reader.get_mut().flush();
            continue;
        }

        let mut out = Vec::new();
        let verb = rest.split(' ').next().unwrap().to_ascii_uppercase();
        let uid_verb = rest
            .strip_prefix("UID ")
            .map(|r| r.split(' ').next().unwrap().to_ascii_uppercase());
        let mutates = matches!(
            (verb.as_str(), uid_verb.as_deref()),
            ("EXPUNGE", _) | ("UID", Some("STORE" | "MOVE" | "EXPUNGE"))
        );
        if mutates && state.read_only {
            // Like a real server: EXAMINE opens the mailbox read-only.
            out.extend(format!("{tag} NO [READ-ONLY] mailbox is read-only\r\n").bytes());
            drop(state);
            let _ = reader.get_mut().write_all(&out);
            let _ = reader.get_mut().flush();
            continue;
        }
        match (verb.as_str(), uid_verb.as_deref()) {
            ("LOGIN", _) => out.extend(format!("{tag} OK logged in\r\n").bytes()),
            ("CAPABILITY", _) => out.extend(
                format!("* CAPABILITY {}\r\n{tag} OK done\r\n", state.capabilities).bytes(),
            ),
            ("ENABLE", _) => {
                let arg = rest[verb.len() + 1..].trim();
                let mut enabled = Vec::new();
                for token in arg.split_whitespace() {
                    if state
                        .capabilities
                        .split_whitespace()
                        .any(|c| c.eq_ignore_ascii_case(token))
                    {
                        enabled.push(token);
                    }
                }
                if !enabled.is_empty() {
                    out.extend(format!("* ENABLED {}\r\n", enabled.join(" ")).bytes());
                }
                out.extend(format!("{tag} OK enabled\r\n").bytes());
            }
            ("LIST", _) => {
                for mailbox in state.mailboxes.iter().filter(|mailbox| !mailbox.unlisted) {
                    let name = if mailbox.literal {
                        format!("{{{}}}\r\n{}", mailbox.name.len(), mailbox.name)
                    } else {
                        let quoted = mailbox.name.replace('\\', "\\\\").replace('"', "\\\"");
                        format!("\"{quoted}\"")
                    };
                    out.extend(format!("* LIST ({}) \"/\" {name}\r\n", mailbox.attributes).bytes());
                }
                out.extend(format!("{tag} OK listed\r\n").bytes());
            }
            ("CREATE", _) => {
                let (raw_name, _) = take_astring(&rest[verb.len() + 1..]);
                let name = if state.strip_trailing_delimiter {
                    raw_name
                        .strip_suffix('/')
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&raw_name)
                        .to_string()
                } else {
                    raw_name
                };
                if state.find(&name).is_some() {
                    out.extend(
                        format!("{tag} NO [ALREADYEXISTS] mailbox already exists\r\n").bytes(),
                    );
                } else {
                    let is_literal = !name.is_ascii() && !state.quote_utf8_list;
                    let is_unlisted = state.unlisted_creates;
                    state.mailboxes.push(Mailbox {
                        name,
                        attributes: String::new(),
                        literal: is_literal,
                        unlisted: is_unlisted,
                        uid_validity: vec![Some(100)],
                        selects: 0,
                        vanish: Vec::new(),
                        next_uid: 1,
                        messages: Vec::new(),
                    });
                    out.extend(format!("{tag} OK created\r\n").bytes());
                }
            }
            ("SELECT" | "EXAMINE", _) => {
                let (name, _) = take_astring(&rest[verb.len() + 1..]);
                match state.find(&name) {
                    Some(index) => {
                        state.selected = Some(index);
                        state.read_only = verb == "EXAMINE";
                        let access = if state.read_only {
                            "READ-ONLY"
                        } else {
                            "READ-WRITE"
                        };
                        let mailbox = &mut state.mailboxes[index];
                        mailbox.selects += 1;
                        let opened = mailbox.selects;
                        let gone: Vec<u32> = mailbox
                            .vanish
                            .iter()
                            .filter(|(n, _)| *n == opened)
                            .map(|(_, uid)| *uid)
                            .collect();
                        mailbox.messages.retain(|m| !gone.contains(&m.uid));
                        let validity = mailbox
                            .uid_validity
                            .get(mailbox.selects - 1)
                            .or(mailbox.uid_validity.last())
                            .copied()
                            .flatten();
                        out.extend(format!("* {} EXISTS\r\n", mailbox.messages.len()).bytes());
                        out.extend(b"* 0 RECENT\r\n");
                        if let Some(value) = validity {
                            out.extend(format!("* OK [UIDVALIDITY {value}] ok\r\n").bytes());
                        }
                        out.extend(format!("* OK [UIDNEXT {}] ok\r\n", mailbox.next_uid).bytes());
                        out.extend(format!("{tag} OK [{access}] selected\r\n").bytes());
                    }
                    None => out.extend(format!("{tag} NO no such mailbox\r\n").bytes()),
                }
            }
            ("UID", Some("SEARCH")) => {
                let index = state.selected.unwrap();
                let uids = matching_uids(&state.mailboxes[index].messages, &rest[11..]);
                let list: Vec<String> = uids.iter().map(u32::to_string).collect();
                out.extend(format!("* SEARCH {}\r\n{tag} OK searched\r\n", list.join(" ")).bytes());
            }
            ("UID", Some("SORT")) => {
                let index = state.selected.unwrap();
                let query = rest.strip_prefix("UID SORT (REVERSE DATE) UTF-8 ").unwrap();
                let mut uids = matching_uids(&state.mailboxes[index].messages, query);
                uids.sort_unstable_by(|a, b| b.cmp(a));
                let list: Vec<String> = uids.iter().map(u32::to_string).collect();
                out.extend(format!("* SORT {}\r\n{tag} OK sorted\r\n", list.join(" ")).bytes());
            }
            ("UID", Some("FETCH")) => {
                let index = state.selected.unwrap();
                let mut parts = rest[10..].splitn(2, ' ');
                let wanted = uid_set(parts.next().unwrap());
                let items = parts.next().unwrap();
                if items == "(UID X-GM-MSGID)" {
                    for (position, message) in state.mailboxes[index].messages.iter().enumerate() {
                        if let (true, Some(id)) = (wanted.contains(&message.uid), message.gmail_id)
                        {
                            out.extend(
                                format!(
                                    "* {} FETCH (X-GM-MSGID {id} UID {})\r\n",
                                    position + 1,
                                    message.uid
                                )
                                .bytes(),
                            );
                        }
                    }
                    out.extend(format!("{tag} OK fetched\r\n").bytes());
                    drop(state);
                    let _ = reader.get_mut().write_all(&out);
                    let _ = reader.get_mut().flush();
                    continue;
                }
                let section = items
                    .split_once("BODY.PEEK[")
                    .map(|(_, after)| after.split_once(']').unwrap().0.to_string())
                    .unwrap();
                for (position, message) in state.mailboxes[index].messages.iter().enumerate() {
                    if !wanted.contains(&message.uid) {
                        continue;
                    }
                    let payload: &[u8] = if section.is_empty() {
                        &message.raw
                    } else {
                        let end = message
                            .raw
                            .windows(4)
                            .position(|w| w == b"\r\n\r\n")
                            .map_or(message.raw.len(), |p| p + 4);
                        &message.raw[..end]
                    };
                    let flags: Vec<&str> = [
                        (message.deleted, "\\Deleted"),
                        (message.seen, "\\Seen"),
                        (message.flagged, "\\Flagged"),
                        (message.answered, "\\Answered"),
                    ]
                    .into_iter()
                    .filter_map(|(set, name)| set.then_some(name))
                    .collect();
                    let flags = flags.join(" ");
                    let arrival = message
                        .arrival
                        .map(|(secs, zone)| {
                            format!(" INTERNALDATE \"{}\"", internaldate(secs, zone))
                        })
                        .unwrap_or_default();
                    out.extend(
                        format!(
                            "* {} FETCH (UID {} FLAGS ({flags}) RFC822.SIZE {}{arrival} BODY[{section}] {{{}}}\r\n",
                            position + 1,
                            message.uid,
                            message.raw.len(),
                            payload.len()
                        )
                        .bytes(),
                    );
                    out.extend_from_slice(payload);
                    out.extend(b")\r\n");
                }
                out.extend(state.unsolicited_fetch.bytes());
                out.extend(format!("{tag} OK fetched\r\n").bytes());
            }
            ("UID", Some("STORE")) => {
                let index = state.selected.unwrap();
                let mut parts = rest[10..].splitn(2, ' ');
                let wanted = uid_set(parts.next().unwrap());
                let operation = parts.next().unwrap();
                let (value, flag) = match operation.split_once(" (") {
                    Some(("+FLAGS", flag)) => (true, flag.trim_end_matches(')')),
                    Some(("-FLAGS", flag)) => (false, flag.trim_end_matches(')')),
                    _ => panic!("unsupported STORE: {operation}"),
                };
                for message in &mut state.mailboxes[index].messages {
                    if wanted.contains(&message.uid) {
                        match flag {
                            "\\Deleted" => message.deleted = value,
                            "\\Seen" => message.seen = value,
                            "\\Flagged" => message.flagged = value,
                            other => panic!("unsupported flag: {other}"),
                        }
                    }
                }
                out.extend(format!("{tag} OK stored\r\n").bytes());
            }
            ("UID", Some(verb @ ("COPY" | "MOVE"))) => {
                let index = state.selected.unwrap();
                let after = &rest[verb.len() + 5..];
                let (set, target) = after.split_once(' ').unwrap();
                let wanted = uid_set(set);
                let (target, _) = take_astring(target);
                let target = state.find(&target).unwrap();
                let moved: Vec<Message> = state.mailboxes[index]
                    .messages
                    .iter()
                    .filter(|m| wanted.contains(&m.uid))
                    .cloned()
                    .collect();
                for mut copy in moved {
                    copy.uid = state.mailboxes[target].next_uid;
                    copy.deleted = false;
                    state.mailboxes[target].next_uid += 1;
                    state.mailboxes[target].messages.push(copy);
                }
                if verb == "MOVE" {
                    state.mailboxes[index]
                        .messages
                        .retain(|m| !wanted.contains(&m.uid));
                }
                out.extend(format!("{tag} OK done\r\n").bytes());
            }
            ("UID", Some("EXPUNGE")) => {
                let index = state.selected.unwrap();
                let wanted = uid_set(&rest[12..]);
                state.mailboxes[index]
                    .messages
                    .retain(|m| !(m.deleted && wanted.contains(&m.uid)));
                out.extend(format!("{tag} OK expunged\r\n").bytes());
            }
            ("EXPUNGE", _) => {
                let index = state.selected.unwrap();
                state.mailboxes[index].messages.retain(|m| !m.deleted);
                out.extend(format!("{tag} OK expunged\r\n").bytes());
            }
            ("STATUS", _) => {
                let (name, _) = take_astring(&rest[7..]);
                match state.status.get(&name) {
                    Some(line) => out.extend(format!("{line}\r\n{tag} OK status\r\n").bytes()),
                    None => out.extend(format!("{tag} NO no status\r\n").bytes()),
                }
            }
            ("GETQUOTAROOT", _) => {
                out.extend(format!("{}{tag} OK quota\r\n", state.quota).bytes());
            }
            ("LOGOUT", _) => {
                out.extend(format!("* BYE\r\n{tag} OK bye\r\n").bytes());
                drop(state);
                let _ = reader.get_mut().write_all(&out);
                let _ = reader.get_mut().flush();
                return;
            }
            _ => out.extend(format!("{tag} BAD unsupported\r\n").bytes()),
        }
        drop(state);
        let _ = reader.get_mut().write_all(&out);
        let _ = reader.get_mut().flush();
    }
}

fn slashmail(port: u16, dir: &Path, args: &[&str]) -> Output {
    let config = dir.join("config.toml");
    std::fs::write(&config, "").unwrap();
    Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir)
        .arg("--config")
        .arg(&config)
        .args(["--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["-u", "user@example.com"])
        .args(args)
        .env("SLASHMAIL_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn run(state: State, args: &[&str]) -> (Output, State) {
    let dir = tempfile::tempdir().unwrap();
    run_in(state, dir.path(), args)
}

fn run_in(state: State, dir: &Path, args: &[&str]) -> (Output, State) {
    let server = Server::start(state);
    let output = slashmail(server.port, dir, args);
    (output, server.finish())
}

/// Run the CLI with one named account (`a0`, `a1`, ...) per scripted server.
fn run_accounts(states: Vec<State>, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let servers: Vec<Server> = states.into_iter().map(Server::start).collect();
    let config: String = servers
        .iter()
        .enumerate()
        .map(|(index, server)| {
            format!(
                "[[accounts]]\nname = \"a{index}\"\nhost = \"127.0.0.1\"\nport = {}\n\
                 user = \"user@example.com\"\npass_env = \"SCRIPTED_PASS\"\n\n",
                server.port
            )
        })
        .collect();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir.path())
        .arg("--config")
        .arg(&path)
        .args(args)
        .env("SCRIPTED_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .env_remove("SLASHMAIL_PASS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    for server in servers {
        server.finish();
    }
    output
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout(output),
        stderr(output)
    );
}

fn assert_failure(output: &Output, message: &str) {
    assert!(
        !output.status.success(),
        "unexpected success:\n{}",
        stdout(output)
    );
    assert!(
        stderr(output).contains(message),
        "stderr lacks {message:?}:\n{}",
        stderr(output)
    );
}

/// A handled error: exit status 1 with a rendered `Error:` line (a panic or
/// signal would exit differently).
fn assert_controlled_failure(output: &Output) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    assert!(stderr(output).starts_with("Error: "), "{}", stderr(output));
    assert!(!stderr(output).contains("panicked"), "{}", stderr(output));
}

fn mutations(commands: &[String]) -> Vec<&String> {
    commands
        .iter()
        .filter(|c| {
            [
                "UID STORE",
                "UID COPY",
                "UID MOVE",
                "UID EXPUNGE",
                "EXPUNGE",
                "APPEND",
            ]
            .iter()
            .any(|verb| c.starts_with(verb))
        })
        .collect()
}

fn opens_mailbox(command: &str) -> bool {
    command.starts_with("SELECT") || command.starts_with("EXAMINE")
}

fn inbox_with_target_and_deleted_neighbor(capabilities: &str) -> State {
    let mut neighbor = message(9, "Unrelated");
    neighbor.deleted = true;
    State::new(capabilities)
        .mailbox("INBOX", &[Some(10)], &[message(7, "Target"), neighbor])
        .mailbox("Trash", &[Some(20)], &[])
        .mailbox("Archive", &[Some(30)], &[])
}

#[test]
fn move_help_and_missing_destination_are_parsed_without_connecting() {
    let help = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .args(["move", "--help"])
        .output()
        .unwrap();
    assert_success(&help);
    let text = stdout(&help);
    assert!(text.contains("--dest <DEST>"), "{text}");
    assert!(text.contains("--to <TO>"), "{text}");

    let server = Server::start(State::new("IMAP4rev1 MOVE"));
    let dir = tempfile::tempdir().unwrap();
    let output = slashmail(
        server.port,
        dir.path(),
        &["move", "--to", "Archive", "--yes"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("--dest"));
    assert!(server.finish().commands.is_empty());
}

#[test]
fn remote_plaintext_is_refused_before_password_or_network() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    for args in [vec!["search"], vec!["draft", "--to", "someone@example.com"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .arg("--config")
            .arg(&config)
            .args(["--host", "mail.example.invalid", "-u", "user@example.com"])
            .args(&args)
            .env_remove("SLASHMAIL_PASS")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_failure(
            &output,
            "IMAP connections to non-loopback hosts require TLS",
        );
        assert!(!stderr(&output).contains("password"), "{}", stderr(&output));
    }
}

#[test]
fn move_capability_moves_only_the_selected_uid() {
    let (output, state) = run(
        inbox_with_target_and_deleted_neighbor("IMAP4rev1 MOVE UIDPLUS"),
        &["move", "--subject", "Target", "--dest", "Archive", "--yes"],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 7 "Archive""#]);
    assert_eq!(state.uids("INBOX"), [9]);
    assert_eq!(state.uids("Archive"), [1]);
}

#[test]
fn uidplus_fallback_expunges_only_the_moved_uid() {
    let (output, state) = run(
        inbox_with_target_and_deleted_neighbor("IMAP4rev1 UIDPLUS"),
        &["delete", "--subject", "Target", "--yes"],
    );
    assert_success(&output);
    assert_eq!(
        mutations(&state.commands),
        [
            r#"UID COPY 7 "Trash""#,
            r"UID STORE 7 +FLAGS (\Deleted)",
            "UID EXPUNGE 7"
        ]
    );
    assert_eq!(
        state.uids("INBOX"),
        [9],
        "unrelated \\Deleted message was expunged"
    );
    assert_eq!(state.uids("Trash"), [1]);
}

#[test]
fn servers_without_move_or_uidplus_are_refused_before_mutation() {
    let (output, state) = run(
        inbox_with_target_and_deleted_neighbor("IMAP4rev1"),
        &["move", "--subject", "Target", "--dest", "Archive", "--yes"],
    );
    assert_failure(
        &output,
        "Safe move requires server support for MOVE or UIDPLUS",
    );
    assert!(
        mutations(&state.commands).is_empty(),
        "{:?}",
        state.commands
    );
    assert_eq!(state.uids("INBOX"), [7, 9]);
}

#[test]
fn failure_after_copy_is_reported_once_without_retry() {
    let (output, state) = run(
        inbox_with_target_and_deleted_neighbor("IMAP4rev1 UIDPLUS")
            .fail("UID STORE", "store refused"),
        &["delete", "--subject", "Target", "--yes"],
    );
    assert_failure(&output, "failed after COPY");
    let copies = state
        .commands
        .iter()
        .filter(|c| c.starts_with("UID COPY"))
        .count();
    assert_eq!(copies, 1);
    assert!(!state.commands.iter().any(|c| c.contains("EXPUNGE")));
}

#[test]
fn changed_or_missing_uidvalidity_blocks_every_uid_action() {
    for later in [Some(11), None] {
        for args in [
            vec!["delete", "--subject", "Target", "--yes"],
            vec!["move", "--subject", "Target", "--dest", "Archive", "--yes"],
            vec!["mark", "--subject", "Target", "--read", "--yes"],
            vec!["export", "--subject", "Target", "--yes", "-o", "out"],
            vec!["read", "--subject", "Target"],
        ] {
            let state = State::new("IMAP4rev1 MOVE UIDPLUS")
                .mailbox("INBOX", &[Some(10), later], &[message(7, "Target")])
                .mailbox("Trash", &[Some(20)], &[])
                .mailbox("Archive", &[Some(30)], &[]);
            let dir = tempfile::tempdir().unwrap();
            let (output, state) = run_in(state, dir.path(), &args);
            assert_failure(
                &output,
                "Mailbox UIDVALIDITY changed; search again before acting",
            );
            assert!(
                mutations(&state.commands).is_empty(),
                "{args:?}: {:?}",
                state.commands
            );
            assert!(
                !state.commands.iter().any(|c| c.contains("BODY.PEEK[]")),
                "{args:?} fetched a body after the identity changed"
            );
            assert!(!dir.path().join("out").join("INBOX_7.eml").exists());
        }
    }
}

#[test]
fn unchanged_uidvalidity_allows_the_action() {
    let state = State::new("IMAP4rev1 MOVE")
        .mailbox("INBOX", &[Some(10), Some(10)], &[message(7, "Target")])
        .mailbox("Archive", &[Some(30)], &[]);
    let (output, state) = run(
        state,
        &["move", "--subject", "Target", "--dest", "Archive", "--yes"],
    );
    assert_success(&output);
    assert_eq!(state.uids("Archive"), [1]);
}

#[test]
fn non_ascii_search_uses_utf8_literals_with_literal_plus() {
    let target = message(3, "café menu");
    let state = || {
        State::new("IMAP4rev1 LITERAL+ SORT").mailbox(
            "INBOX",
            &[Some(1)],
            &[target.clone(), message(4, "cafe menu")],
        )
    };

    let (output, server) = run(state(), &["search", "--subject", "café", "--json"]);
    assert_success(&output);
    assert!(server
        .commands
        .contains(&"UID SORT (REVERSE DATE) UTF-8 SUBJECT {5+}\r\ncafé".to_string()));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["uid"], 3);

    // SORT failure falls back to SEARCH with the same encoding and filters.
    let (output, server) = run(
        state().fail("UID SORT", "sort unavailable"),
        &["search", "--subject", "café", "--to", "a\"b", "--json"],
    );
    assert_success(&output);
    assert!(server
        .commands
        .contains(&"UID SEARCH CHARSET UTF-8 SUBJECT {5+}\r\ncafé TO \"a\\\"b\"".to_string()));

    let (output, server) = run(
        State::new("IMAP4rev1 LITERAL+").mailbox(
            "INBOX",
            &[Some(1)],
            std::slice::from_ref(&target),
        ),
        &["count", "--subject", "café", "--from", "Zoë"],
    );
    assert_success(&output);
    assert!(server
        .commands
        .contains(&"UID SEARCH CHARSET UTF-8 SUBJECT {5+}\r\ncafé FROM {4+}\r\nZoë".to_string()));
}

#[test]
fn non_ascii_search_without_literal_plus_fails_before_searching() {
    for args in [
        vec!["search", "--subject", "café"],
        vec!["search", "--subject", "café", "--all-folders"],
        vec!["count", "--subject", "café", "--all-folders"],
    ] {
        let (output, state) = run(
            State::new("IMAP4rev1 SORT").mailbox("INBOX", &[Some(1)], &[message(3, "café")]),
            &args,
        );
        assert_failure(
            &output,
            "Non-ASCII search requires server support for LITERAL+ or LITERAL-",
        );
        assert!(
            !state
                .commands
                .iter()
                .any(|c| c.starts_with("LIST") || opens_mailbox(c) || c.starts_with("UID")),
            "{args:?}: {:?}",
            state.commands
        );
    }

    let (output, _) = run(
        State::new("IMAP4rev1 SORT").mailbox("INBOX", &[Some(1)], &[message(3, "cafe")]),
        &["search", "--subject", "cafe"],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("1 message(s)"));
}

#[test]
fn limited_search_without_sort_fetches_only_the_newest_headers() {
    let now = now_secs();
    // First day of the client's 7-day SINCE window.
    let window_start = (now - 7 * DAY).div_euclid(DAY) * DAY;
    let mut messages = vec![
        dated_message(1, "Newest", &rfc2822(now - 3600, 0)),
        // Inside the 7-day window by its date, in the window's first day.
        dated_message(2, "Window edge", &rfc2822(window_start + 3600, 0)),
        // Dated (and, with no arrival time, filed) the day before the window
        // in its own zone (-11:00), so SINCE excludes it, yet 9 hours newer
        // than "Window edge".
        dated_message(
            3,
            "Western zone",
            &rfc2822(window_start + 10 * 3600, -11 * 60),
        ),
    ];
    // Enough old matches that fetching every header would be slow; their
    // higher UIDs must not make them rank as newer.
    messages.extend(
        (4..=603).map(|uid| dated_message(uid, "Old", &rfc2822(1_600_000_000 + i64::from(uid), 0))),
    );
    let state =
        |capabilities: &str| State::new(capabilities).mailbox("INBOX", &[Some(1)], &messages);

    let (output, server) = run(state("IMAP4rev1"), &["search", "--limit", "2", "--json"]);
    assert_success(&output);
    assert_eq!(uids(&output), [1, 3]);
    assert_eq!(
        fetched_headers(&server.commands),
        3,
        "{:?}",
        server.commands
    );

    // Recent windows hold too few matches: every header is fetched.
    let (output, server) = run(state("IMAP4rev1"), &["search", "--limit", "4", "--json"]);
    assert_success(&output);
    assert_eq!(uids(&output), [1, 3, 2, 603]);
    assert_eq!(fetched_headers(&server.commands), 603);

    // `--all-folders` orders every folder by date on the client, so a SORT
    // server narrows the same way instead of fetching every match.
    let (output, server) = run(
        state("IMAP4rev1 SORT"),
        &["search", "--all-folders", "--limit", "2", "--json"],
    );
    assert_success(&output);
    assert_eq!(uids(&output), [1, 3]);
    assert_eq!(fetched_headers(&server.commands), 3);
}

#[test]
fn a_date_after_arrival_neither_pins_a_message_nor_changes_limited_results() {
    let now = now_secs();
    let at = |uid, subject, date: i64, arrival: i64| {
        dated_message(uid, subject, &rfc2822(date, 0)).arrived(arrival)
    };
    let mut messages = vec![
        at(1, "Newest", now - 3600, now - 3600),
        at(2, "Second", now - 7200, now - 7200),
        // Dated ten minutes ago but arrived in 2020, as with a wrong clock or
        // a forged date.
        at(3, "Future date", now - 600, 1_600_000_000),
    ];
    messages.extend((4..=603).map(|uid| {
        let time = 1_600_000_000 + i64::from(uid);
        at(uid, "Old", time, time)
    }));
    let state = || State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &messages);

    // More than the matches: no narrowing, every header is fetched. A date
    // more than a day after arrival does not put the message first.
    let (output, _) = run(state(), &["search", "--limit", "700", "--json"]);
    assert_success(&output);
    let full = uids(&output);
    assert_eq!(full[..2], [1, 2]);

    let (output, server) = run(state(), &["search", "--limit", "2", "--json"]);
    assert_success(&output);
    assert_eq!(uids(&output), full[..2]);
    assert_eq!(fetched_headers(&server.commands), 2);

    // Merged folders are ordered the same way: the future date sorts just
    // after its arrival (2020), above the older 2020 messages.
    let (output, _) = run(
        state(),
        &["search", "--all-folders", "--limit", "3", "--json"],
    );
    assert_success(&output);
    assert_eq!(uids(&output), [1, 2, 3]);
}

#[test]
fn windows_allow_for_servers_that_date_arrivals_in_their_own_zone() {
    let now = now_secs();
    // First day of the client's 7-day SINCE window.
    let window_start = (now - 7 * DAY).div_euclid(DAY) * DAY;
    let mut messages = vec![
        dated_message(1, "Newest", &rfc2822(now - 3600, 0)).arrived(now - 3600),
        dated_message(2, "In window", &rfc2822(window_start + 26 * 3600, 0))
            .arrived(window_start + 26 * 3600),
        // Arrived at 05:00 UTC on the window's first day, which a -07:00
        // server files under the day before, so SINCE excludes it. Its Date
        // is 23 hours later, so it sorts above "In window".
        dated_message(3, "West of UTC", &rfc2822(window_start + 28 * 3600, 0))
            .arrived_in(window_start + 5 * 3600, -7 * 60),
    ];
    messages.extend((4..=603).map(|uid| {
        let time = 1_600_000_000 + i64::from(uid);
        dated_message(uid, "Old", &rfc2822(time, 0)).arrived(time)
    }));
    let state = || State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &messages);

    let (output, _) = run(state(), &["search", "--limit", "700", "--json"]);
    assert_success(&output);
    assert_eq!(uids(&output)[..3], [1, 3, 2]);
    let (output, _) = run(state(), &["search", "--limit", "2", "--json"]);
    assert_success(&output);
    assert_eq!(uids(&output), [1, 3]);
}

#[test]
fn all_accounts_merge_picks_the_newest_across_accounts() {
    let base = 1_790_812_800; // 2026-10-01T00:00:00Z
    let at = |uid, subject, date: i64, arrival: i64| {
        dated_message(uid, subject, &rfc2822(date, 0)).arrived(arrival)
    };
    // This scripted SORT returns the highest UID first, as RFC 5256 SORT
    // does for "Future date": its Date header is months after it arrived.
    let accounts = || {
        vec![
            State::new("IMAP4rev1 SORT").mailbox(
                "INBOX",
                &[Some(1)],
                &[
                    at(1, "Yesterday", base - DAY, base - DAY),
                    at(2, "Today", base, base),
                    at(9, "Future date", base + 92 * DAY, base - 30 * DAY),
                ],
            ),
            State::new("IMAP4rev1").mailbox(
                "INBOX",
                &[Some(1)],
                &[at(1, "Two weeks ago", base - 16 * DAY, base - 16 * DAY)],
            ),
        ]
    };
    let subjects = |output: &Output| -> Vec<String> {
        let rows: serde_json::Value = serde_json::from_str(&stdout(output)).unwrap();
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["subject"].as_str().unwrap().to_string())
            .collect()
    };

    let output = run_accounts(
        accounts(),
        &["search", "--all-accounts", "--limit", "2", "--json"],
    );
    assert_success(&output);
    assert_eq!(subjects(&output), ["Today", "Yesterday"]);

    // The merge orders by the date capped at arrival: "Future date" ranks
    // below the other account's message.
    let output = run_accounts(
        accounts(),
        &["search", "--all-accounts", "--limit", "3", "--json"],
    );
    assert_success(&output);
    assert_eq!(subjects(&output), ["Today", "Yesterday", "Two weeks ago"]);

    let output = run_accounts(accounts(), &["read", "--all-accounts", "--json"]);
    assert_success(&output);
    assert_eq!(subjects(&output), ["Today"]);
}

#[test]
fn proton_bridge_label_views_are_left_out_of_all_folders() {
    // Proton Bridge's layout: a message sits in one regular folder and is
    // also listed in each of its labels and, when starred, in Starred.
    let state = |greeting: &str| {
        let mut state = State::new("IMAP4rev1 MOVE UIDPLUS")
            .mailbox("INBOX", &[Some(1)], &[message(1, "Labelled")])
            .mailbox("Archive", &[Some(2)], &[message(2, "Starred one")])
            .special("Labels", "\\Noselect")
            .mailbox("Labels/Work", &[Some(3)], &[message(7, "Labelled")])
            .mailbox("Starred", &[Some(4)], &[message(8, "Starred one")])
            .special("Folders", "\\Noselect")
            .mailbox("Folders/Projects", &[Some(5)], &[message(3, "Filed")]);
        let starred = state.find("Starred").unwrap();
        state.mailboxes[starred].attributes = "\\Flagged".to_string();
        state.greeting = greeting.to_string();
        state
    };
    let folders = |output: &Output| -> Vec<String> {
        let rows: serde_json::Value = serde_json::from_str(&stdout(output)).unwrap();
        let mut folders: Vec<String> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["folder"].as_str().unwrap().to_string())
            .collect();
        folders.sort();
        folders
    };
    let bridge = "[CAPABILITY IMAP4rev1] ProtonMailBridge 03.23.01 - gluon session ID 7";

    let (output, _) = run(state(bridge), &["search", "--all-folders", "--json"]);
    assert_success(&output);
    assert_eq!(folders(&output), ["Archive", "Folders/Projects", "INBOX"]);
    let (output, _) = run(state(bridge), &["count", "--all-folders", "--json"]);
    assert_success(&output);
    let counts: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(counts["total"], 3);

    // Other servers: those folders hold real copies and are searched.
    let (output, _) = run(
        state("Dovecot ready."),
        &["search", "--all-folders", "--json"],
    );
    assert_success(&output);
    assert_eq!(
        folders(&output),
        [
            "Archive",
            "Folders/Projects",
            "INBOX",
            "Labels/Work",
            "Starred"
        ]
    );
}

#[test]
fn count_and_attachments_open_folders_the_server_does_not_list() {
    let state = || {
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .unlisted("Hidden", &[message(4, "Hidden mail")])
    };
    let (output, _) = run(state(), &["count", "-f", "Hidden", "--json"]);
    assert_success(&output);
    let count: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(count, serde_json::json!({"folder": "Hidden", "count": 1}));

    let (output, _) = run(state(), &["attachments", "-f", "Hidden", "4", "--json"]);
    assert_success(&output);

    // Searches and actions still require a listed folder.
    let (output, _) = run(state(), &["search", "-f", "Hidden"]);
    assert_failure(&output, "Folder 'Hidden' does not exist");
}

fn fetched_headers(commands: &[String]) -> usize {
    commands
        .iter()
        .filter_map(|c| c.strip_prefix("UID FETCH "))
        .map(|c| uid_set(c.split(' ').next().unwrap()).len())
        .sum()
}

fn uids(output: &Output) -> Vec<u64> {
    let rows: serde_json::Value = serde_json::from_str(&stdout(output)).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["uid"].as_u64().unwrap())
        .collect()
}

#[test]
fn all_folders_limit_picks_the_newest_by_date_across_folders() {
    // This scripted SORT returns the highest UID first, as an RFC 5256 server
    // does for an undated message that arrived last.
    let undated = raw_message(
        10,
        b"From: a@example.com\r\nSubject: Undated\r\n\r\nbody\r\n",
    );
    for capabilities in ["IMAP4rev1 SORT", "IMAP4rev1"] {
        let (output, _) = run(
            State::new(capabilities)
                .mailbox(
                    "A",
                    &[Some(1)],
                    &[
                        dated_message(2, "Recent", "Thu, 2 Apr 2026 10:00:00 +0000"),
                        undated.clone(),
                    ],
                )
                .mailbox(
                    "B",
                    &[Some(2)],
                    &[dated_message(1, "Old", "Wed, 1 Jan 2020 10:00:00 +0000")],
                ),
            &["search", "--all-folders", "--limit", "1", "--json"],
        );
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(rows[0]["subject"], "Recent", "{capabilities}");
    }
}

#[test]
fn gmail_label_copies_are_listed_and_counted_once() {
    let shared = |uid| dated_message(uid, "Shared", "Wed, 1 Apr 2026 12:00:00 +0000").gmail_id(100);
    let state = |capabilities: &str| {
        State::new(capabilities)
            // Gmail lists user labels such as "Work" before INBOX.
            .mailbox(
                "Work",
                &[Some(1)],
                &[shared(1), message(2, "Work only").gmail_id(200)],
            )
            .mailbox(
                "INBOX",
                &[Some(2)],
                &[
                    shared(5),
                    dated_message(6, "Same date", "Wed, 1 Apr 2026 12:00:00 +0000").gmail_id(600),
                ],
            )
            .mailbox(
                "[Gmail]/Important",
                &[Some(3)],
                &[shared(9), message(3, "Important only").gmail_id(300)],
            )
            .mailbox("Archive", &[Some(4)], &[])
    };
    let rows = |output: &Output| -> Vec<(String, u64)> {
        let rows: serde_json::Value = serde_json::from_str(&stdout(output)).unwrap();
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["folder"].as_str().unwrap().to_string(),
                    row["uid"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let gmail = "IMAP4rev1 MOVE X-GM-EXT-1";

    // One row per message, from INBOX when the message is there.
    let (output, _) = run(state(gmail), &["search", "--all-folders", "--json"]);
    assert_success(&output);
    let all = rows(&output);
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            ("INBOX".to_string(), 5),
            ("INBOX".to_string(), 6),
            ("Work".to_string(), 2),
            ("[Gmail]/Important".to_string(), 3),
        ]
    );

    // A limit returns the start of the full list, even when the cut falls
    // between messages with the same date.
    let (output, _) = run(
        state(gmail),
        &["search", "--all-folders", "--limit", "1", "--json"],
    );
    assert_success(&output);
    assert_eq!(rows(&output), all[..1]);

    // Folders keep their own counts; the total counts each message once.
    let (output, _) = run(state(gmail), &["count", "--all-folders", "--json"]);
    assert_success(&output);
    let counts: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        counts,
        serde_json::json!({"folders": [
            {"folder": "Work", "count": 2},
            {"folder": "INBOX", "count": 2},
            {"folder": "[Gmail]/Important", "count": 2},
        ], "total": 4})
    );

    // Actions take the kept copy only.
    let (output, server) = run(
        state(gmail),
        &[
            "move",
            "--all-folders",
            "--subject",
            "Shared",
            "--dest",
            "Archive",
            "--yes",
        ],
    );
    assert_success(&output);
    assert_eq!(mutations(&server.commands), [r#"UID MOVE 5 "Archive""#]);

    // Other servers: every folder copy is a distinct message.
    let (output, server) = run(
        state("IMAP4rev1 MOVE"),
        &["search", "--all-folders", "--json"],
    );
    assert_success(&output);
    assert_eq!(rows(&output).len(), 6);
    assert!(!server.commands.iter().any(|c| c.contains("X-GM-MSGID")));
}

#[test]
fn non_ascii_search_with_literal_minus_is_limited_to_4096_byte_literals() {
    // Gmail advertises LITERAL- (RFC 7888), not LITERAL+.
    let state = || {
        State::new("IMAP4rev1 LITERAL-").mailbox("INBOX", &[Some(1)], &[message(3, "café menu")])
    };
    let (output, server) = run(state(), &["search", "--subject", "café", "--json"]);
    assert_success(&output);
    assert!(server
        .commands
        .contains(&"UID SEARCH CHARSET UTF-8 SUBJECT {5+}\r\ncafé".to_string()));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows[0]["uid"], 3);

    let largest = "é".repeat(2048);
    let (output, server) = run(state(), &["count", "--subject", &largest]);
    assert_success(&output);
    assert!(server
        .commands
        .iter()
        .any(|c| c.starts_with("UID SEARCH CHARSET UTF-8 SUBJECT {4096+}\r\n")));

    let too_long = format!("{largest}a");
    let (output, server) = run(state(), &["count", "--subject", &too_long]);
    assert_failure(
        &output,
        "Non-ASCII search terms over 4096 bytes require server support for LITERAL+",
    );
    assert!(!server.commands.iter().any(|c| c.starts_with("UID")));
}

#[test]
fn noselect_containers_are_never_opened_or_counted() {
    let state = || {
        let mut state = State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[message(3, "Inbox mail")])
            .special("[Gmail]", "\\HasChildren \\Noselect")
            .mailbox("[Gmail]/Starred", &[Some(2)], &[message(4, "Starred mail")]);
        state.status.insert(
            "INBOX".into(),
            r#"* STATUS "INBOX" (MESSAGES 1 UNSEEN 1 RECENT 0)"#.into(),
        );
        state
    };
    let touches_container = |commands: &[String]| {
        commands
            .iter()
            .any(|c| c.ends_with(" \"[Gmail]\"") || c.contains(" \"[Gmail]\" "))
    };

    for args in [
        vec!["search", "--all-folders", "--json"],
        vec!["count", "--all-folders"],
    ] {
        let (output, server) = run(state(), &args);
        assert_success(&output);
        assert!(!stderr(&output).contains("Warning"), "{}", stderr(&output));
        assert!(
            !touches_container(&server.commands),
            "{:?}",
            server.commands
        );
    }

    let (output, server) = run(state(), &["status"]);
    assert_success(&output);
    assert!(
        !touches_container(&server.commands),
        "{:?}",
        server.commands
    );
    let table = stdout(&output);
    assert!(table.contains("[Gmail]/Starred"));
    assert!(!table.contains("[Gmail] "), "{table}");
}

#[test]
fn modified_utf7_folder_names_display_decoded_and_accept_either_form() {
    let wire = "[Gmail]/Messages envoy&AOk-s";
    let state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox("INBOX", &[Some(1)], &[])
            .mailbox(wire, &[Some(2)], &[message(5, "Sent report")])
            .mailbox("R&-D", &[Some(3)], &[])
            .mailbox("Clients&-Partners-2024", &[Some(4)], &[])
            // Not valid modified UTF-7: a raw UTF-8 name, and a run that
            // decodes to ESC and would hide the "A" of "AINBOX".
            .literal("Ärger")
            .mailbox("&ABs-AINBOX", &[Some(5)], &[])
    };

    // Displayed and listed forms both resolve to the listed name, which is
    // what the server receives.
    for (folder, listed) in [
        ("[Gmail]/Messages envoyés", wire),
        (wire, wire),
        ("Clients&Partners-2024", "Clients&-Partners-2024"),
        ("Ärger", "Ärger"),
    ] {
        let (output, server) = run(state(), &["search", "-f", folder, "--json"]);
        assert_success(&output);
        assert!(
            server.commands.contains(&format!("EXAMINE \"{listed}\"")),
            "{folder}: {:?}",
            server.commands
        );
    }

    // JSON keeps the listed name so it can be passed back; the table decodes it.
    let (output, _) = run(state(), &["search", "--all-folders", "--json"]);
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows[0]["folder"], wire);
    let (output, _) = run(state(), &["search", "--all-folders"]);
    assert_success(&output);
    assert!(stdout(&output).contains("Messages envoyés"));
    assert!(!stdout(&output).contains("&AOk-"));

    let (output, _) = run(state(), &["status"]);
    assert_success(&output);
    let table = stdout(&output);
    assert!(table.contains("[Gmail]/Messages envoyés"));
    assert!(table.contains("R&D"));
    assert!(table.contains("Clients&Partners-2024"));
    assert!(table.contains("Ärger"));
    assert!(table.contains("&ABs-AINBOX"), "{table}");
    assert!(!table.contains("&AOk-"));

    // A plain `&` resolves to its `&-` listing; missing names show as typed.
    let (output, server) = run(
        state(),
        &[
            "move",
            "-f",
            "[Gmail]/Messages envoyés",
            "--dest",
            "R&D",
            "--yes",
        ],
    );
    assert_success(&output);
    assert_eq!(server.uids("R&-D"), [1]);
    let (output, _) = run(state(), &["search", "-f", "Brouillons modifiés"]);
    assert_failure(&output, "Folder 'Brouillons modifiés' does not exist");
}

#[test]
fn folder_lookup_is_exact_and_rejects_control_characters() {
    let name = r#"Projects "Q1" \ *%"#;
    let (output, state) = run(
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .mailbox("Projects", &[Some(2)], &[])
            .mailbox(name, &[Some(3)], &[message(5, "Quarterly")]),
        &["search", "-f", name],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("Quarterly"));
    assert!(state.commands.contains(&r#"LIST "" *"#.to_string()));
    assert!(state
        .commands
        .contains(&r#"EXAMINE "Projects \"Q1\" \\ *%""#.to_string()));

    let (output, state) = run(
        State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]),
        &["search", "-f", "Projects"],
    );
    assert_failure(&output, "does not exist");
    assert!(!state.commands.iter().any(|c| opens_mailbox(c)));

    for folder in ["INBOX\r\nA1 DELETE INBOX", "INBOX\u{85}", "INBOX\u{1b}"] {
        for command in ["count", "search"] {
            let (output, state) = run(
                State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]),
                &[command, "-f", folder],
            );
            assert_failure(&output, "Folder name must not contain control characters");
            assert!(!state
                .commands
                .iter()
                .any(|c| c.contains("DELETE") || opens_mailbox(c)));
        }
    }
}

#[test]
fn all_folders_skips_special_use_mailboxes_but_not_substring_matches() {
    let state = || {
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[message(1, "Hello")])
            .mailbox("Small mail", &[Some(2)], &[message(1, "Hello small")])
            .special("Everything", "\\All")
            .special("Deleted Items", "\\HasChildren \\Trash")
            .mailbox("Deleted Items/Old", &[Some(3)], &[message(1, "Hello old")])
            .special("Junk Email", "\\HasNoChildren \\Junk")
    };
    let (output, server) = run(state(), &["count", "--all-folders", "--subject", "Hello"]);
    assert_success(&output);
    let opened: Vec<&String> = server
        .commands
        .iter()
        .filter(|c| opens_mailbox(c))
        .collect();
    // Read-only commands never open a mailbox read-write.
    assert_eq!(opened, [r#"EXAMINE "INBOX""#, r#"EXAMINE "Small mail""#]);
    assert!(stdout(&output).contains("1 message(s) in Small mail"));

    let (output, _) = run(state(), &["search", "--all-folders", "--json"]);
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let folders: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["folder"].as_str().unwrap())
        .collect();
    assert!(folders.contains(&"Small mail"));
    assert!(!folders.contains(&"Everything"));
}

#[test]
fn literal_and_escaped_mailbox_names_round_trip() {
    let literal = r"Work\Plans";
    let quoted = r#"A"B"#;
    let mut state = State::new("IMAP4rev1")
        .mailbox("INBOX", &[Some(1)], &[])
        .literal(literal)
        .mailbox(quoted, &[Some(2)], &[]);
    state.status.insert(
        literal.into(),
        "* STATUS {10}\r\nWork\\Plans (MESSAGES 3 UNSEEN 2 RECENT 1)".into(),
    );
    state.status.insert(
        quoted.into(),
        r#"* STATUS "A\"B" (MESSAGES 5 UNSEEN 1 RECENT 0)"#.into(),
    );
    let (output, server) = run(state, &["status"]);
    assert_success(&output);
    assert!(server
        .commands
        .contains(&r#"STATUS "Work\\Plans" (MESSAGES UNSEEN RECENT)"#.to_string()));
    let table = stdout(&output);
    let cells = |name: &str| -> Vec<String> {
        table
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}:\n{table}"))
            .split(['│', '┆'])
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .map(str::to_string)
            .collect()
    };
    assert_eq!(cells(literal), [literal, "3", "2", "1"]);
    assert_eq!(cells(quoted), [quoted, "5", "1", "0"]);

    let (output, server) = run(
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .literal(literal),
        &["count", "--all-folders"],
    );
    assert_success(&output);
    assert!(server
        .commands
        .contains(&r#"EXAMINE "Work\\Plans""#.to_string()));
}

#[test]
fn status_reports_exact_counts_and_unknown_for_malformed_responses() {
    let mut state = State::new("IMAP4rev1")
        .mailbox("Projects (2024)", &[Some(1)], &[])
        .mailbox("Broken", &[Some(2)], &[])
        .mailbox("Refused", &[Some(3)], &[]);
    state.status.insert(
        "Projects (2024)".into(),
        r#"* STATUS "Projects (2024)" (MESSAGES 5 UNSEEN 1 RECENT 0)"#.into(),
    );
    state
        .status
        .insert("Broken".into(), r#"* STATUS "Broken" (MESSAGES x)"#.into());
    let (output, _) = run(state, &["status"]);
    assert_success(&output);
    let table = stdout(&output);
    let row = |name: &str| {
        table
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}:\n{table}"))
            .split(['│', '┆'])
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(row("Projects (2024)"), ["Projects (2024)", "5", "1", "0"]);
    assert_eq!(row("Broken"), ["Broken", "?", "?", "?"]);
    assert_eq!(row("Refused"), ["Refused", "?", "?", "?"]);
}

#[test]
fn quota_reports_every_resource_and_propagates_malformed_responses() {
    let quota = |lines: &str| {
        let mut state = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
        state.quota = lines.to_string();
        state
    };

    let (output, _) = run(
        quota("* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 100 1000 MESSAGE 999 1000)\r\n"),
        &["quota"],
    );
    assert_success(&output);
    let table = stdout(&output);
    let storage = table.lines().find(|l| l.contains("STORAGE")).unwrap();
    assert!(storage.contains("100K") && storage.contains("1000K") && storage.contains("10.0%"));
    let messages = table.lines().find(|l| l.contains("MESSAGE")).unwrap();
    assert!(messages.contains("999") && messages.contains("1000") && messages.contains("99.9%"));

    let (output, _) = run(
        quota("* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" ()\r\n"),
        &["quota"],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("No quota information available."));

    let (output, _) = run(quota("* QUOTA \"\" (STORAGE ten 1000)\r\n"), &["quota"]);
    assert!(!output.status.success());
}

#[test]
fn server_errors_are_rendered_inertly() {
    let (output, _) = run(
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .fail("EXAMINE", "\u{1b}]52;c;cHduZWQ=\u{7}\u{1b}[2Jdenied"),
        &["count"],
    );
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.starts_with("Error: "), "{text}");
    assert!(text.contains("denied"));
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{7}'),
        "{text:?}"
    );
}

fn nested_multipart(depth: usize) -> Vec<u8> {
    let mut message = b"Content-Type: text/plain\r\n\r\nDeep body".to_vec();
    for index in 0..depth {
        let boundary = format!("depth{index}");
        let mut outer =
            format!("Content-Type: multipart/mixed; boundary={boundary}\r\n\r\n--{boundary}\r\n")
                .into_bytes();
        outer.extend_from_slice(&message);
        outer.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        message = outer;
    }
    let mut raw = b"From: sender@example.com\r\nSubject: Deep\r\nDate: Mon, 1 Apr 2026 10:00:00 +0000\r\nMessage-ID: <deep@example.com>\r\nMIME-Version: 1.0\r\n".to_vec();
    raw.extend_from_slice(&message);
    raw
}

#[test]
fn parser_depth_limit_is_a_controlled_failure_on_every_path() {
    let state = |depth| {
        State::new("IMAP4rev1 UIDPLUS")
            .mailbox(
                "INBOX",
                &[Some(1)],
                &[raw_message(4, &nested_multipart(depth))],
            )
            .special("Drafts", "\\Drafts")
    };

    let (output, _) = run(state(100), &["read", "--uid", "4", "--json"]);
    assert_success(&output);
    assert!(stdout(&output).contains("Deep body"));

    let (output, _) = run(state(101), &["read", "--uid", "4", "--json"]);
    assert_controlled_failure(&output);
    assert!(
        output.stdout.is_empty(),
        "partial JSON: {}",
        stdout(&output)
    );

    let (output, _) = run(state(101), &["read", "--uid", "4"]);
    assert_success(&output);
    assert!(stderr(&output).contains("Warning: failed to parse message"));
    assert!(stdout(&output).contains("Deep body"));

    let dir = tempfile::tempdir().unwrap();
    let (output, _) = run_in(
        state(101),
        dir.path(),
        &["attachments", "4", "--save", "-o", "saved"],
    );
    assert_controlled_failure(&output);
    assert!(!dir.path().join("saved").exists());

    let server = Server::start(state(101));
    let mut child = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .arg("--config")
        .arg({
            let config = dir.path().join("config.toml");
            std::fs::write(&config, "").unwrap();
            config
        })
        .current_dir(dir.path())
        .args(["--host", "127.0.0.1", "--port", &server.port.to_string()])
        .args(["-u", "user@example.com", "reply", "4"])
        .env("SLASHMAIL_PASS", "secret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"Thanks").unwrap();
    let output = child.wait_with_output().unwrap();
    let state = server.finish();
    assert_controlled_failure(&output);
    assert!(!state.commands.iter().any(|c| c.starts_with("APPEND")));
}

#[test]
fn unsolicited_fetch_responses_never_join_the_action_set() {
    // Without SORT the result set comes from SEARCH plus FETCH, so a flag
    // change reported for another message must not become a row.
    let mut state = State::new("IMAP4rev1 MOVE")
        .mailbox(
            "INBOX",
            &[Some(10)],
            &[message(7, "Target"), message(9, "Unrelated")],
        )
        .mailbox("Archive", &[Some(30)], &[]);
    state.unsolicited_fetch = "* 2 FETCH (UID 9 FLAGS (\\Seen))\r\n".into();
    let (output, state) = run(
        state,
        &["move", "--subject", "Target", "--dest", "Archive", "--yes"],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 7 "Archive""#]);
    assert_eq!(state.uids("INBOX"), [9]);
    assert!(stdout(&output).contains("Moved 1 message(s)"));

    // A late flags-only response for a matched message keeps its headers.
    let mut state =
        State::new("IMAP4rev1 SORT").mailbox("INBOX", &[Some(10)], &[message(7, "Target")]);
    state.unsolicited_fetch = "* 1 FETCH (UID 7 FLAGS (\\Seen))\r\n".into();
    let (output, _) = run(state, &["search", "--subject", "Target", "--json"]);
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["subject"], "Target");
    assert_eq!(rows[0]["message_id"], "<7@example.com>");
}

#[test]
fn receipts_count_only_messages_the_server_still_has() {
    let mut state = State::new("IMAP4rev1 MOVE")
        .mailbox(
            "INBOX",
            &[Some(10)],
            &[message(7, "Target"), message(8, "Target")],
        )
        .mailbox("Archive", &[Some(30)], &[]);
    // Another client expunges UID 8 between the search and the move.
    state.mailboxes[0].vanish.push((2, 8));
    let (output, state) = run(
        state,
        &["move", "--subject", "Target", "--dest", "Archive", "--yes"],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 7 "Archive""#]);
    let text = stdout(&output);
    assert!(text.contains("Moved 1 message(s) to Archive."), "{text}");
    assert!(text.contains("1 message(s) no longer existed"), "{text}");

    // A failure in a later folder reports the updates already made.
    let (output, state) = run(
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(10)], &[message(7, "Target")])
            .mailbox("Work", &[Some(20)], &[message(8, "Target")])
            .fail("UID STORE 8 ", "store refused"),
        &[
            "mark",
            "--all-folders",
            "--subject",
            "Target",
            "--read",
            "--yes",
        ],
    );
    assert_failure(&output, "(1 already updated)");
    assert_eq!(state.flags("INBOX", 7), (true, false));
    assert_eq!(state.flags("Work", 8), (false, false));

    // A second flag change failing after the first succeeded is reported.
    let (output, state) = run(
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(10)], &[message(7, "Target")])
            .fail("UID STORE 7 +FLAGS (\\Flagged)", "store refused"),
        &[
            "mark",
            "--subject",
            "Target",
            "--read",
            "--set-flagged",
            "--yes",
        ],
    );
    assert_failure(&output, "(0 already updated; 1 more partly updated)");
    assert_eq!(state.flags("INBOX", 7), (true, false));

    // Without failures every requested change is applied to the matches only.
    let (output, state) = run(
        State::new("IMAP4rev1").mailbox(
            "INBOX",
            &[Some(10)],
            &[message(7, "Target"), message(9, "Other")],
        ),
        &[
            "mark",
            "--subject",
            "Target",
            "--read",
            "--set-flagged",
            "--yes",
        ],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("Updated 1 message(s)."));
    assert_eq!(state.flags("INBOX", 7), (true, true));
    assert_eq!(state.flags("INBOX", 9), (false, false));
}

#[test]
fn empty_text_filters_are_rejected_before_opening_a_mailbox() {
    for args in [
        vec!["delete", "--from", "", "--yes"],
        vec!["mark", "--subject", "\u{1b}", "--read", "--yes"],
        vec!["search", "--to", "  "],
    ] {
        let (output, state) = run(
            inbox_with_target_and_deleted_neighbor("IMAP4rev1 MOVE"),
            &args,
        );
        assert_failure(&output, "must not be empty");
        assert!(
            !state.commands.iter().any(|c| opens_mailbox(c)),
            "{args:?}: {:?}",
            state.commands
        );
    }
}

#[test]
fn moves_never_take_messages_from_their_destination() {
    let state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox("INBOX", &[Some(10)], &[message(7, "Target")])
            .mailbox("Archive", &[Some(30)], &[message(3, "Target")])
            .special("Deleted Items", "\\Trash")
    };
    let (output, server) = run(
        state(),
        &[
            "move",
            "--all-folders",
            "--subject",
            "Target",
            "--dest",
            "Archive",
            "--dry-run",
        ],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("1 message(s) would be moved"));
    // A dry run only examines mailboxes.
    let opened: Vec<&String> = server
        .commands
        .iter()
        .filter(|c| opens_mailbox(c))
        .collect();
    assert_eq!(opened, [r#"EXAMINE "INBOX""#]);

    let (output, server) = run(
        state(),
        &[
            "move",
            "--all-folders",
            "--subject",
            "Target",
            "--dest",
            "Archive",
            "--yes",
        ],
    );
    assert_success(&output);
    assert_eq!(mutations(&server.commands), [r#"UID MOVE 7 "Archive""#]);
    assert_eq!(server.uids("Archive"), [3, 4]);

    let (output, server) = run(
        state(),
        &[
            "move",
            "-f",
            "Archive",
            "--subject",
            "Target",
            "--dest",
            "Archive",
            "--yes",
        ],
    );
    assert_failure(&output, "Source and destination folder are the same");
    assert!(mutations(&server.commands).is_empty());
}

#[test]
fn folder_and_all_folders_conflict_without_connecting() {
    let server = Server::start(State::new("IMAP4rev1 MOVE"));
    let dir = tempfile::tempdir().unwrap();
    let output = slashmail(
        server.port,
        dir.path(),
        &["delete", "-f", "Newsletters", "--all-folders", "--yes"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--all-folders"),
        "{}",
        stderr(&output)
    );
    assert!(server.finish().commands.is_empty());
}

fn generate_tls_identity(
    dir: &Path,
    prefix: &str,
    cn: &str,
    san: &str,
) -> Option<(PathBuf, Identity)> {
    let openssl_ok = Command::new("openssl")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !openssl_ok {
        eprintln!("skipping TLS test: openssl CLI not available");
        return None;
    }

    let cnf = dir.join(format!("{prefix}_openssl.cnf"));
    let key = dir.join(format!("{prefix}_key.pem"));
    let key_pkcs8 = dir.join(format!("{prefix}_key_pkcs8.pem"));
    let cert = dir.join(format!("{prefix}_cert.pem"));
    std::fs::write(
        &cnf,
        format!(
            "[req]\ndistinguished_name = dn\nx509_extensions = v3_ext\nprompt = no\n\n\
             [dn]\nCN = {cn}\n\n\
             [v3_ext]\nbasicConstraints = critical, CA:TRUE\n\
             keyUsage = critical, digitalSignature, keyEncipherment, keyCertSign\n\
             extendedKeyUsage = serverAuth\n\
             subjectAltName = {san}\n"
        ),
    )
    .unwrap();

    let req = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .args(["-days", "1", "-config"])
        .arg(&cnf)
        .output()
        .unwrap();
    assert!(
        req.status.success(),
        "openssl req failed: {}",
        String::from_utf8_lossy(&req.stderr)
    );

    let pkcs8 = Command::new("openssl")
        .args(["pkcs8", "-topk8", "-nocrypt", "-in"])
        .arg(&key)
        .arg("-out")
        .arg(&key_pkcs8)
        .output()
        .unwrap();
    assert!(
        pkcs8.status.success(),
        "openssl pkcs8 failed: {}",
        String::from_utf8_lossy(&pkcs8.stderr)
    );

    let cert_bytes = std::fs::read(&cert).unwrap();
    let key_bytes = std::fs::read(&key_pkcs8).unwrap();
    let identity = Identity::from_pkcs8(&cert_bytes, &key_bytes).unwrap();
    Some((cert, identity))
}

fn run_in_with_stdin(state: State, dir: &Path, args: &[&str], stdin_data: &str) -> (Output, State) {
    let server = Server::start(state);
    let config = dir.join("config.toml");
    std::fs::write(&config, "").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir)
        .arg("--config")
        .arg(&config)
        .args(["--host", "127.0.0.1", "--port", &server.port.to_string()])
        .args(["-u", "user@example.com"])
        .args(args)
        .env("SLASHMAIL_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_data.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (output, server.finish())
}

fn run_with_stdin(state: State, args: &[&str], stdin_data: &str) -> (Output, State) {
    let dir = tempfile::tempdir().unwrap();
    run_in_with_stdin(state, dir.path(), args, stdin_data)
}

#[test]
fn tls_rejects_untrusted_self_signed_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let Some((_cert, identity)) = generate_tls_identity(
        dir.path(),
        "untrusted",
        "127.0.0.1",
        "IP:127.0.0.1,DNS:localhost",
    ) else {
        return;
    };

    let server = Server::start_tls(
        State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[message(1, "Secret")]),
        identity,
    );
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir.path())
        .arg("--config")
        .arg(&config)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &server.port.to_string(),
            "--tls",
            "-u",
            "user@example.com",
            "count",
        ])
        .env("SLASHMAIL_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let state = server.finish();
    assert_failure(&output, "Failed to TLS-connect to");
    assert!(state.commands.is_empty(), "{:?}", state.commands);
}

#[test]
fn tls_rejects_hostname_mismatch_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, identity)) = generate_tls_identity(
        dir.path(),
        "mismatch",
        "wrong.example.invalid",
        "DNS:wrong.example.invalid",
    ) else {
        return;
    };

    let server = Server::start_tls(
        State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[message(1, "Secret")]),
        identity,
    );
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_slashmail"));
    cmd.current_dir(dir.path())
        .arg("--config")
        .arg(&config)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &server.port.to_string(),
            "--tls",
            "-u",
            "user@example.com",
            "count",
        ])
        .env("SLASHMAIL_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null());
    // On OpenSSL backends, trust the ephemeral cert so failure proves hostname verification.
    if cfg!(any(
        all(unix, not(target_os = "macos")),
        feature = "vendored-openssl"
    )) {
        cmd.env("SSL_CERT_FILE", &cert);
    }
    let output = cmd.output().unwrap();
    let state = server.finish();
    assert_failure(&output, "Failed to TLS-connect to");
    assert!(state.commands.is_empty(), "{:?}", state.commands);
}

#[cfg(any(all(unix, not(target_os = "macos")), feature = "vendored-openssl"))]
#[test]
fn tls_trusted_certificate_completes_login_and_imap_commands() {
    let dir = tempfile::tempdir().unwrap();
    let Some((cert, identity)) = generate_tls_identity(
        dir.path(),
        "trusted",
        "127.0.0.1",
        "IP:127.0.0.1,DNS:localhost",
    ) else {
        return;
    };

    // Exercise `--tls` CLI flag with `search`.
    let server = Server::start_tls(
        State::new("IMAP4rev1 SORT").mailbox("INBOX", &[Some(1)], &[message(1, "Encrypted")]),
        identity.clone(),
    );
    let config = dir.path().join("config_cli.toml");
    std::fs::write(&config, "").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir.path())
        .arg("--config")
        .arg(&config)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &server.port.to_string(),
            "--tls",
            "-u",
            "user@example.com",
            "search",
            "--subject",
            "Encrypted",
            "--json",
        ])
        .env("SLASHMAIL_PASS", "secret")
        .env("SSL_CERT_FILE", &cert)
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let state = server.finish();
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows[0]["uid"], 1);
    assert!(state.commands.iter().any(|c| c.starts_with("LOGIN ")));
    assert!(state.commands.iter().any(|c| c.starts_with("UID SORT ")));

    // Exercise `tls = true` in config file with `count`.
    let server = Server::start_tls(
        State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[message(1, "Encrypted")]),
        identity,
    );
    let config = dir.path().join("config_file.toml");
    std::fs::write(
        &config,
        format!(
            "host = \"127.0.0.1\"\nport = {}\ntls = true\nuser = \"user@example.com\"\n",
            server.port
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir.path())
        .arg("--config")
        .arg(&config)
        .args(["count"])
        .env("SLASHMAIL_PASS", "secret")
        .env("SSL_CERT_FILE", &cert)
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let state = server.finish();
    assert_success(&output);
    assert!(stdout(&output).contains("1 message(s) in INBOX"));
    assert!(state.commands.iter().any(|c| c.starts_with("LOGIN ")));
    assert!(state.commands.iter().any(|c| c.starts_with("UID SEARCH ")));
}

#[test]
fn draft_and_reply_appenduid_and_special_use_discovery() {
    let state = || {
        State::new("IMAP4rev1 UIDPLUS")
            .mailbox("INBOX", &[Some(10)], &[message(4, "Source topic")])
            .special("My Drafts", "\\HasNoChildren \\Drafts")
    };

    let (output, server) = run_with_stdin(
        state(),
        &[
            "draft",
            "--to",
            "recipient@example.com",
            "--subject",
            "New draft",
            "--json",
        ],
        "Draft body",
    );
    assert_success(&output);
    let receipt: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(receipt["folder"], "My Drafts");
    assert_eq!(receipt["uid"], 1);
    assert_eq!(receipt["subject"], "New draft");
    assert_eq!(receipt["to"], serde_json::json!(["recipient@example.com"]));
    assert!(server
        .commands
        .iter()
        .any(|c| c.starts_with(r#"APPEND "My Drafts" (\Draft)"#)));
    assert!(!server
        .commands
        .iter()
        .any(|c| c.starts_with("UID SEARCH HEADER")));

    let (output, server) = run_with_stdin(state(), &["reply", "4", "--json"], "Reply body");
    assert_success(&output);
    let receipt: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(receipt["folder"], "My Drafts");
    assert_eq!(receipt["uid"], 1);
    assert_eq!(receipt["subject"], "Re: Source topic");
    assert_eq!(receipt["to"], serde_json::json!(["sender@example.com"]));
    assert!(server
        .commands
        .iter()
        .any(|c| c.starts_with(r#"APPEND "My Drafts" (\Draft)"#)));
}

#[test]
fn draft_and_reply_recover_uid_without_appenduid() {
    let state = || {
        let mut s = State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(10)], &[message(4, "Source topic")])
            .mailbox("My Drafts", &[Some(20)], &[message(10, "Old draft")])
            .append_mode(AppendMode::NoAppendUid);
        let idx = s.find("My Drafts").unwrap();
        s.mailboxes[idx].attributes = "\\Drafts".to_string();
        s
    };

    for (args, expected_subject) in [
        (
            vec![
                "draft",
                "--to",
                "recipient@example.com",
                "--subject",
                "Recovered draft",
                "--json",
            ],
            "Recovered draft",
        ),
        (vec!["reply", "4", "--json"], "Re: Source topic"),
    ] {
        let (output, server) = run_with_stdin(state(), &args, "Body text");
        assert_success(&output);
        let receipt: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(receipt["folder"], "My Drafts");
        assert_eq!(receipt["uid"], 11, "{args:?}: {receipt}");
        assert_eq!(receipt["subject"], expected_subject);
        assert!(
            server
                .commands
                .iter()
                .any(|c| c.contains("UID SEARCH HEADER Message-ID")),
            "{:?}",
            server.commands
        );
        assert!(
            server
                .commands
                .iter()
                .any(|c| c.starts_with("UID FETCH 11 BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)]")),
            "{:?}",
            server.commands
        );
    }
}

#[test]
fn draft_and_reply_recover_via_reconnect_after_post_literal_disconnect() {
    let state = || {
        State::new("IMAP4rev1 UIDPLUS")
            .mailbox("INBOX", &[Some(10)], &[message(4, "Source topic")])
            .special("Drafts", "\\Drafts")
            .append_mode(AppendMode::DisconnectAfterLiteral { save_message: true })
    };

    for (args, expected_subject) in [
        (
            vec![
                "draft",
                "--to",
                "recipient@example.com",
                "--subject",
                "Reconnect draft",
                "--json",
            ],
            "Reconnect draft",
        ),
        (vec!["reply", "4", "--json"], "Re: Source topic"),
    ] {
        let (output, server) = run_with_stdin(state(), &args, "Body text");
        assert_success(&output);
        let receipt: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(receipt["folder"], "Drafts");
        assert_eq!(receipt["uid"], 1, "{args:?}: {receipt}");
        assert_eq!(receipt["subject"], expected_subject);
        let logins = server
            .commands
            .iter()
            .filter(|c| c.starts_with("LOGIN "))
            .count();
        assert_eq!(logins, 2, "expected reconnect LOGIN: {:?}", server.commands);
        assert!(server
            .commands
            .iter()
            .any(|c| c.contains("UID SEARCH HEADER Message-ID")));
    }
}

#[test]
fn draft_and_reply_report_saved_uid_unresolved_unknown_and_pre_literal_failures() {
    let base = || {
        State::new("IMAP4rev1 UIDPLUS")
            .mailbox("INBOX", &[Some(10)], &[message(4, "Source topic")])
            .special("Drafts", "\\Drafts")
    };

    // SavedUidUnresolved: APPEND succeeded without UID, and recovery search failed.
    for args in [
        vec!["draft", "--to", "a@example.com", "--subject", "Unresolved"],
        vec!["reply", "4"],
    ] {
        let (output, _) = run_with_stdin(
            base()
                .append_mode(AppendMode::NoAppendUid)
                .fail("UID SEARCH HEADER", "search failed"),
            &args,
            "Body",
        );
        assert_failure(
            &output,
            "The draft was saved, but its UID could not be resolved; inspect the Drafts folder before retrying",
        );
    }

    // SavedUidUnresolved via invalid multi-UID APPENDUID when message cannot be located.
    let (output, _) = run_with_stdin(
        base().append_mode(AppendMode::InvalidAppendUid {
            save_message: false,
        }),
        &["draft", "--to", "a@example.com", "--subject", "Invalid UID"],
        "Body",
    );
    assert_failure(
        &output,
        "The draft was saved, but its UID could not be resolved; inspect the Drafts folder before retrying",
    );

    // Unknown: post-literal disconnect where the draft was not saved on the server.
    for args in [
        vec!["draft", "--to", "a@example.com", "--subject", "Unknown"],
        vec!["reply", "4"],
    ] {
        let (output, server) = run_with_stdin(
            base().append_mode(AppendMode::DisconnectAfterLiteral {
                save_message: false,
            }),
            &args,
            "Body",
        );
        assert_failure(
            &output,
            "The APPEND outcome is unknown after the connection was lost; inspect the Drafts folder before retrying",
        );
        assert_eq!(
            server
                .commands
                .iter()
                .filter(|c| c.starts_with("LOGIN "))
                .count(),
            2
        );
    }

    // PreLiteralFailure: server rejects APPEND before `+`.
    let (output, _) = run_with_stdin(
        base().append_mode(AppendMode::PreLiteralNo("append refused".to_string())),
        &["draft", "--to", "a@example.com", "--subject", "Refused"],
        "Body",
    );
    assert_failure(
        &output,
        "Draft was not saved because APPEND failed before message upload",
    );
}

#[test]
fn status_all_accounts_aggregates_folders_and_totals() {
    let mut s0 = State::new("IMAP4rev1")
        .mailbox("INBOX", &[Some(1)], &[])
        .special("[Gmail]", "\\Noselect")
        .mailbox("Archive", &[Some(2)], &[]);
    s0.status.insert(
        "INBOX".into(),
        r#"* STATUS "INBOX" (MESSAGES 4 UNSEEN 1 RECENT 0)"#.into(),
    );
    s0.status.insert(
        "Archive".into(),
        r#"* STATUS "Archive" (MESSAGES 6 UNSEEN 0 RECENT 1)"#.into(),
    );

    let mut s1 = State::new("IMAP4rev1")
        .mailbox("INBOX", &[Some(1)], &[])
        .mailbox("Broken", &[Some(2)], &[]);
    s1.status.insert(
        "INBOX".into(),
        r#"* STATUS "INBOX" (MESSAGES 3 UNSEEN 2 RECENT 1)"#.into(),
    );

    let output = run_accounts(vec![s0, s1], &["status", "--all-accounts"]);
    assert_success(&output);
    let table = stdout(&output);
    assert!(table.contains("Account"), "{table}");
    assert!(table.contains("a0"), "{table}");
    assert!(table.contains("a1"), "{table}");
    assert!(table.contains("Archive"), "{table}");
    assert!(table.contains("Broken"), "{table}");
    assert!(table.contains('?'), "{table}");
    let total_line = table.lines().find(|l| l.contains("Total")).unwrap();
    assert!(
        total_line.contains("13") && total_line.contains('3') && total_line.contains('2'),
        "{total_line}"
    );
}

#[test]
fn quota_all_accounts_and_partial_capability_failure() {
    let mut s0 = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
    s0.quota = "* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 100 1000 MESSAGE 5 100)\r\n".into();
    let mut s1 = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
    s1.quota = "* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 800 1000)\r\n".into();

    let output = run_accounts(vec![s0, s1], &["quota", "--all-accounts"]);
    assert_success(&output);
    let table = stdout(&output);
    assert!(table.contains("Account"), "{table}");
    assert!(table.contains("a0"), "{table}");
    assert!(table.contains("a1"), "{table}");
    assert!(table.contains("10.0%"), "{table}");
    assert!(table.contains("80.0%"), "{table}");

    // Mixed QUOTA + non-QUOTA succeeds (exit 0), warning about the unsupported account.
    let mut q0 = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
    q0.quota = "* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 100 1000)\r\n".into();
    let q1 = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let output = run_accounts(vec![q0, q1], &["quota", "--all-accounts"]);
    assert_success(&output);
    let table = stdout(&output);
    assert!(table.contains("a0"), "{table}");
    assert!(table.contains("10.0%"), "{table}");
    assert!(!table.contains("a1"), "{table}");
    let err = stderr(&output);
    assert!(err.contains("Warning:"), "{err}");
    assert!(err.contains("a1"), "{err}");
    assert!(err.contains("does not support QUOTA"), "{err}");

    let mut q0 = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
    q0.quota = "* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 100 1000)\r\n".into();
    let q1 = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let output = run_accounts(vec![q0, q1], &["quota", "--all-accounts", "--json"]);
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{rows}");
    assert_eq!(arr[0]["account"], "a0");
    assert!(stderr(&output).contains("does not support QUOTA"));

    // Mixed QUOTA + non-QUOTA + fatal login failure prints supported quota, warns + errors, exits 1.
    let mut q0 = State::new("IMAP4rev1 QUOTA").mailbox("INBOX", &[Some(1)], &[]);
    q0.quota = "* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 100 1000)\r\n".into();
    let q1 = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let q2 = State::new("IMAP4rev1")
        .mailbox("INBOX", &[Some(1)], &[])
        .fail("LOGIN ", "auth rejected");
    let output = run_accounts(vec![q0, q1, q2], &["quota", "--all-accounts"]);
    assert_eq!(output.status.code(), Some(1));
    let table = stdout(&output);
    assert!(table.contains("a0"), "{table}");
    assert!(table.contains("10.0%"), "{table}");
    let err = stderr(&output);
    assert!(err.contains("Warning:") && err.contains("a1"), "{err}");
    assert!(err.contains("a2") && err.contains("auth rejected"), "{err}");
    assert!(!err.contains("Account 'a2': Account 'a2':"), "{err}");

    // All accounts lacking QUOTA fails with empty stdout and reports every account.
    let q0 = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let q1 = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let output = run_accounts(vec![q0, q1], &["quota", "--all-accounts"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    let err = stderr(&output);
    assert!(err.contains("a0") && err.contains("a1"), "{err}");
    assert!(
        err.contains("No accounts support the QUOTA extension"),
        "{err}"
    );

    // Single-account quota without QUOTA stays a failure with empty stdout.
    let single = State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]);
    let (output, _) = run(single, &["quota"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(stderr(&output).contains("does not support QUOTA"));
}

#[test]
fn count_all_accounts_all_folders_reports_table_and_json() {
    let accounts = || {
        vec![
            State::new("IMAP4rev1")
                .mailbox("INBOX", &[Some(1)], &[message(1, "Hit A")])
                .mailbox(
                    "Work",
                    &[Some(2)],
                    &[message(2, "Hit B"), message(3, "Hit C")],
                )
                .special("Trash", "\\Trash"),
            State::new("IMAP4rev1")
                .mailbox("INBOX", &[Some(1)], &[message(1, "Hit D")])
                .special("Junk", "\\Junk"),
        ]
    };

    let output = run_accounts(
        accounts(),
        &[
            "count",
            "--all-accounts",
            "--all-folders",
            "--subject",
            "Hit",
        ],
    );
    assert_success(&output);
    let table = stdout(&output);
    assert!(table.contains("a0") && table.contains("a1"), "{table}");
    assert!(table.contains("Work") && table.contains("Total"), "{table}");

    let output = run_accounts(
        accounts(),
        &[
            "count",
            "--all-accounts",
            "--all-folders",
            "--subject",
            "Hit",
            "--json",
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json["total"], 4);
    assert_eq!(json["accounts"][0]["account"], "a0");
    assert_eq!(json["accounts"][0]["total"], 3);
    assert_eq!(json["accounts"][1]["account"], "a1");
    assert_eq!(json["accounts"][1]["total"], 1);
}

#[test]
fn mutating_commands_reject_all_accounts_without_connecting() {
    for args in [
        vec!["delete", "--all-accounts", "--yes"],
        vec!["move", "--all-accounts", "--dest", "Archive", "--yes"],
        vec!["export", "--all-accounts", "--yes"],
        vec!["mark", "--all-accounts", "--read", "--yes"],
        vec!["attachments", "--all-accounts", "1"],
    ] {
        let server = Server::start(State::new("IMAP4rev1 MOVE"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[[accounts]]\nname = \"a0\"\nhost = \"127.0.0.1\"\nport = {}\n\
                 user = \"user@example.com\"\npass_env = \"SCRIPTED_PASS\"\n",
                server.port
            ),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .current_dir(dir.path())
            .arg("--config")
            .arg(&path)
            .args(&args)
            .env("SCRIPTED_PASS", "secret")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let state = server.finish();
        assert_failure(&output, "--all-accounts");
        assert!(
            state.commands.is_empty(),
            "{args:?} connected: {:?}",
            state.commands
        );
    }
}

#[test]
fn uidplus_fallback_failure_after_store_before_expunge_reports_phase() {
    let (output, state) = run(
        inbox_with_target_and_deleted_neighbor("IMAP4rev1 UIDPLUS")
            .fail("UID EXPUNGE", "expunge refused"),
        &["delete", "--subject", "Target", "--yes"],
    );
    assert_failure(&output, "UID EXPUNGE failed after COPY and STORE");
    assert_eq!(
        mutations(&state.commands),
        [
            r#"UID COPY 7 "Trash""#,
            r"UID STORE 7 +FLAGS (\Deleted)",
            "UID EXPUNGE 7"
        ]
    );
    assert_eq!(state.uids("Trash"), [1]);
    assert_eq!(state.uids("INBOX"), [7, 9]);
    let inbox = &state.mailboxes[state.find("INBOX").unwrap()];
    assert!(inbox.messages.iter().find(|m| m.uid == 7).unwrap().deleted);
}

#[test]
fn export_conflict_exits_with_partial_summary_and_preserves_existing() {
    let m1 = message(1, "Already");
    let m2 = message(2, "Fresh");
    let m3 = message(3, "Conflict");
    let state =
        State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[m1.clone(), m2.clone(), m3.clone()]);

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("INBOX_1.eml"), &m1.raw).unwrap();
    let conflicting =
        b"From: other@example.com\r\nMessage-ID: <different@example.com>\r\n\r\nExisting\r\n";
    std::fs::write(out.join("INBOX_3.eml"), conflicting).unwrap();

    let (output, _) = run_in(state, dir.path(), &["export", "--yes", "-o", "out"]);
    assert_failure(
        &output,
        "1 existing export file(s) hold a different message and were left unchanged (1 exported, 1 already exported)",
    );
    assert_eq!(std::fs::read(out.join("INBOX_1.eml")).unwrap(), m1.raw);
    assert_eq!(std::fs::read(out.join("INBOX_2.eml")).unwrap(), m2.raw);
    assert_eq!(std::fs::read(out.join("INBOX_3.eml")).unwrap(), conflicting);
}

#[test]
fn attachments_save_rejects_invalid_duplicate_and_existing_destinations() {
    let raw = b"From: sender@example.com\r\n\
                To: user@example.com\r\n\
                Subject: With attachment\r\n\
                Date: Mon, 1 Apr 2026 10:00:00 +0000\r\n\
                Message-ID: <att1@example.com>\r\n\
                MIME-Version: 1.0\r\n\
                Content-Type: multipart/mixed; boundary=b1\r\n\r\n\
                --b1\r\n\
                Content-Type: text/plain\r\n\r\n\
                Hello\r\n\
                --b1\r\n\
                Content-Type: text/plain\r\n\
                Content-Disposition: attachment; filename=\"report.txt\"\r\n\r\n\
                new-report-bytes\r\n\
                --b1--\r\n";
    let state = || State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[raw_message(1, raw)]);

    // Invalid part ID syntax rejected by clap before connecting.
    let server = Server::start(state());
    let dir = tempfile::tempdir().unwrap();
    let output = slashmail(
        server.port,
        dir.path(),
        &["attachments", "1", "--save", "--part", "0"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(server.finish().commands.is_empty());

    // Nonexistent part ID.
    let (output, _) = run(state(), &["attachments", "1", "--save", "--part", "99"]);
    assert_failure(&output, "Attachment part 99 not found");

    // Duplicate part ID.
    let (output, _) = run(
        state(),
        &["attachments", "1", "--save", "--part", "2", "--part", "2"],
    );
    assert_failure(&output, "Duplicate attachment part 2");

    // Overwrite refusal without --force.
    let out = dir.path().join("saved");
    std::fs::create_dir_all(&out).unwrap();
    let existing = out.join("report.txt");
    std::fs::write(&existing, b"keep-existing").unwrap();
    let (output, _) = run_in(
        state(),
        dir.path(),
        &["attachments", "1", "--save", "-o", "saved"],
    );
    assert_failure(&output, "Attachment destination already exists");
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-existing");
}

#[test]
fn completions_and_manpage_smoke_tests() {
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .args(["completions", shell])
            .output()
            .unwrap();
        assert_success(&output);
        let text = stdout(&output);
        assert!(text.contains("slashmail"), "{shell}: {text}");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .arg("manpage")
        .output()
        .unwrap();
    assert_success(&output);
    let man = stdout(&output);
    assert!(man.contains(".TH slashmail"), "{man}");
}

#[test]
fn non_tty_confirmation_prompts_fail_without_mutating() {
    for args in [
        vec!["delete", "--subject", "Target"],
        vec!["move", "--subject", "Target", "--dest", "Archive"],
        vec!["mark", "--subject", "Target", "--read"],
        vec!["export", "--subject", "Target", "-o", "out"],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(inbox_with_target_and_deleted_neighbor("IMAP4rev1 MOVE"));
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_slashmail"));
        cmd.current_dir(dir.path())
            .arg("--config")
            .arg(&config)
            .args(["--host", "127.0.0.1", "--port", &server.port.to_string()])
            .args(["-u", "user@example.com"])
            .args(&args)
            .env("SLASHMAIL_PASS", "secret")
            .env_remove("SLASHMAIL_USER")
            .stdin(Stdio::null());
        // Detach from any controlling terminal/console so inquire cannot read `/dev/tty` or `CONIN$`.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            cmd.creation_flags(DETACHED_PROCESS);
        }
        let output = cmd.output().unwrap();
        let state = server.finish();
        assert!(
            !output.status.success(),
            "{args:?} unexpectedly succeeded:\n{}",
            stdout(&output)
        );
        assert!(
            stderr(&output).starts_with("Error: "),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            mutations(&state.commands).is_empty(),
            "{args:?} mutated server: {:?}",
            state.commands
        );
        assert!(!dir.path().join("out").exists(), "{args:?} created output");
    }
}

#[test]
fn non_ascii_count_omits_charset_when_utf8_accept_is_enabled() {
    let cafe = message(1, "Café invoice");
    let state = State::new("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+").mailbox(
        "INBOX",
        &[Some(1)],
        &[cafe, message(2, "Plain")],
    );
    let (output, state) = run(state, &["count", "--subject", "café", "--json"]);
    assert_success(&output);
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["count"], 1);
    assert!(
        state.commands.iter().any(|c| c == "ENABLE UTF8=ACCEPT"),
        "expected ENABLE UTF8=ACCEPT in {:?}",
        state.commands
    );
    assert!(
        state
            .commands
            .iter()
            .any(|c| c == "UID SEARCH SUBJECT {5+}\r\ncafé"),
        "expected UID SEARCH without CHARSET in {:?}",
        state.commands
    );
}

#[test]
fn utf8_accept_without_enable_capability_falls_back_to_charset_utf8() {
    let cafe = message(1, "Café invoice");
    let state = State::new("IMAP4rev1 UTF8=ACCEPT LITERAL+").mailbox("INBOX", &[Some(1)], &[cafe]);
    let (output, state) = run(state, &["count", "--subject", "café", "--json"]);
    assert_success(&output);
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["count"], 1);
    assert!(
        !state.commands.iter().any(|c| c.starts_with("ENABLE ")),
        "should not send ENABLE without ENABLE capability: {:?}",
        state.commands
    );
    assert!(
        state
            .commands
            .iter()
            .any(|c| c == "UID SEARCH CHARSET UTF-8 SUBJECT {5+}\r\ncafé"),
        "expected CHARSET UTF-8 fallback in {:?}",
        state.commands
    );
}

#[test]
fn uid_targeting_acts_only_on_requested_uids_for_delete_move_mark_and_export() {
    let base_state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[
                    message(1, "First"),
                    message(2, "Second"),
                    message(3, "Third"),
                ],
            )
            .mailbox("Archive", &[Some(20)], &[message(5, "Archived")])
            .special("Trash", "\\Trash")
    };

    // Single-UID delete.
    let (output, state) = run(base_state(), &["delete", "--uid", "2", "--yes"]);
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 2 "Trash""#]);
    assert_eq!(state.uids("INBOX"), [1, 3]);

    // Multi-UID delete.
    let (output, state) = run(
        base_state(),
        &["delete", "--uid", "3", "--uid", "1", "--yes"],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1,3 "Trash""#]);
    assert_eq!(state.uids("INBOX"), [2]);

    // Multi-UID move with duplicate UID deduplicated.
    let (output, state) = run(
        base_state(),
        &[
            "move", "--uid", "2", "--uid", "2", "--uid", "3", "--dest", "Archive", "--yes",
        ],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 2:3 "Archive""#]);
    assert_eq!(state.uids("INBOX"), [1]);
    assert!(stdout(&output).contains("Moved 2 message(s) to Archive."));

    // Single-UID mark and multi-UID mark.
    let (output, state) = run(base_state(), &["mark", "--uid", "2", "--read", "--yes"]);
    assert_success(&output);
    assert_eq!(
        mutations(&state.commands),
        [r#"UID STORE 2 +FLAGS (\Seen)"#]
    );
    assert_eq!(state.flags("INBOX", 1), (false, false));
    assert_eq!(state.flags("INBOX", 2), (true, false));
    assert_eq!(state.flags("INBOX", 3), (false, false));

    let (output, state) = run(
        base_state(),
        &["mark", "--uid", "1", "--uid", "3", "--set-flagged", "--yes"],
    );
    assert_success(&output);
    assert_eq!(
        mutations(&state.commands),
        [r#"UID STORE 1,3 +FLAGS (\Flagged)"#]
    );
    assert_eq!(state.flags("INBOX", 1), (false, true));
    assert_eq!(state.flags("INBOX", 2), (false, false));
    assert_eq!(state.flags("INBOX", 3), (false, true));

    // Multi-UID export writes only requested UIDs and leaves \Seen unset.
    let dir = tempfile::tempdir().unwrap();
    let (output, state) = run_in(
        base_state(),
        dir.path(),
        &["export", "--uid", "1", "--uid", "3", "-o", "out", "--yes"],
    );
    assert_success(&output);
    assert!(mutations(&state.commands).is_empty());
    assert!(dir.path().join("out/INBOX_1.eml").is_file());
    assert!(!dir.path().join("out/INBOX_2.eml").exists());
    assert!(dir.path().join("out/INBOX_3.eml").is_file());
    assert_eq!(state.flags("INBOX", 1), (false, false));
    assert_eq!(state.flags("INBOX", 3), (false, false));

    // Explicit --folder targets a non-INBOX folder.
    let (output, state) = run(
        base_state(),
        &["mark", "-f", "Archive", "--uid", "5", "--read", "--yes"],
    );
    assert_success(&output);
    assert_eq!(state.flags("Archive", 5), (true, false));
    assert_eq!(state.flags("INBOX", 1), (false, false));
}

#[test]
fn uid_targeting_aborts_strictly_when_any_uid_is_missing() {
    let base_state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[message(1, "First"), message(2, "Second")],
            )
            .mailbox("Archive", &[Some(20)], &[])
            .special("Trash", "\\Trash")
    };

    for args in [
        vec!["delete", "--uid", "2", "--uid", "999", "--yes"],
        vec!["delete", "--uid", "2", "--uid", "999", "--dry-run"],
        vec![
            "move", "--uid", "2", "--uid", "999", "--dest", "Archive", "--yes",
        ],
        vec![
            "move",
            "--uid",
            "2",
            "--uid",
            "999",
            "--dest",
            "Archive",
            "--dry-run",
        ],
        vec!["mark", "--uid", "2", "--uid", "999", "--read", "--yes"],
        vec!["mark", "--uid", "2", "--uid", "999", "--read", "--dry-run"],
        vec!["export", "--uid", "2", "--uid", "999", "-o", "out", "--yes"],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (output, state) = run_in(base_state(), dir.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: stderr={}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(
            err.contains("UID(s) 999 not found in 'INBOX'"),
            "{args:?}: {err}"
        );
        assert!(
            mutations(&state.commands).is_empty(),
            "{args:?} mutated server: {:?}",
            state.commands
        );
        assert!(
            !state.commands.iter().any(|c| c.starts_with("UID COPY ")
                || c.starts_with("UID MOVE ")
                || c.starts_with("UID STORE ")),
            "{args:?}: {:?}",
            state.commands
        );
        assert!(
            !dir.path().join("out").exists(),
            "{args:?} created export output"
        );
        assert!(
            !stdout(&output).contains("Dry run:"),
            "{args:?} printed dry-run summary: {}",
            stdout(&output)
        );
        assert_eq!(state.uids("INBOX"), [1, 2]);
        assert_eq!(state.flags("INBOX", 2), (false, false));
    }
}

#[test]
fn uid_targeting_dry_run_previews_matched_messages_without_mutating() {
    let base_state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[message(1, "Alpha"), message(2, "Beta"), message(3, "Gamma")],
            )
            .mailbox("Archive", &[Some(20)], &[])
            .special("Trash", "\\Trash")
    };

    let (output, state) = run(base_state(), &["delete", "--uid", "2", "--dry-run"]);
    assert_success(&output);
    assert!(stdout(&output).contains("Beta"), "{}", stdout(&output));
    assert!(stdout(&output).contains("Dry run: 1 message(s) would be moved to Trash."));
    assert!(mutations(&state.commands).is_empty());
    assert!(!state.commands.iter().any(|c| c.starts_with("SELECT ")));

    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--uid",
            "1",
            "--uid",
            "3",
            "--dest",
            "Archive",
            "--dry-run",
        ],
    );
    assert_success(&output);
    assert!(stdout(&output).contains("Alpha"), "{}", stdout(&output));
    assert!(stdout(&output).contains("Gamma"), "{}", stdout(&output));
    assert!(!stdout(&output).contains("Beta"), "{}", stdout(&output));
    assert!(stdout(&output).contains("Dry run: 2 message(s) would be moved to Archive."));
    assert!(mutations(&state.commands).is_empty());
    assert!(!state.commands.iter().any(|c| c.starts_with("SELECT ")));

    let (output, state) = run(base_state(), &["mark", "--uid", "2", "--read", "--dry-run"]);
    assert_success(&output);
    assert!(stdout(&output).contains("Beta"), "{}", stdout(&output));
    assert!(stdout(&output).contains("Dry run: would mark read 1 message(s)."));
    assert!(mutations(&state.commands).is_empty());
    assert!(!state.commands.iter().any(|c| c.starts_with("SELECT ")));
}

#[test]
fn export_dry_run_previews_planned_paths_without_writing_or_fetching_bodies() {
    let base_state = || {
        State::new("IMAP4rev1").mailbox(
            "INBOX",
            &[Some(1)],
            &[message(1, "Alpha"), message(2, "Beta"), message(3, "Gamma")],
        )
    };

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("preview-out");

    // Filter-based dry-run: lists matched rows and planned .eml files, does not create out_dir or fetch bodies.
    let (output, state) = run_in(
        base_state(),
        dir.path(),
        &[
            "export",
            "--subject",
            "Beta",
            "-o",
            "preview-out",
            "--dry-run",
        ],
    );
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Beta"), "{text}");
    assert!(!text.contains("Alpha"), "{text}");
    assert!(text.contains("INBOX_2.eml"), "{text}");
    assert!(
        text.contains("Dry run: would export 1 message(s) to preview-out."),
        "{text}"
    );
    assert!(!out.exists(), "dry-run must not create output directory");
    assert!(mutations(&state.commands).is_empty());
    assert!(!state.commands.iter().any(|c| c.starts_with("SELECT ")));
    assert!(!state.commands.iter().any(|c| c.contains("BODY.PEEK[]")));

    // UID-targeted dry-run with --force reports overwrite mode without writing.
    let (output, state) = run_in(
        base_state(),
        dir.path(),
        &[
            "export",
            "--uid",
            "1",
            "--uid",
            "3",
            "-o",
            "preview-out",
            "--force",
            "--dry-run",
        ],
    );
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("INBOX_1.eml"), "{text}");
    assert!(text.contains("INBOX_3.eml"), "{text}");
    assert!(
        text.contains(
            "Dry run: would export 2 message(s) to preview-out (overwriting existing .eml files)."
        ),
        "{text}"
    );
    assert!(!out.exists(), "dry-run must not create output directory");
    assert!(!state.commands.iter().any(|c| c.contains("BODY.PEEK[]")));

    // Missing UID under export --dry-run still aborts with exit 1 before previewing.
    let (output, state) = run_in(
        base_state(),
        dir.path(),
        &[
            "export",
            "--uid",
            "1",
            "--uid",
            "999",
            "-o",
            "preview-out",
            "--dry-run",
        ],
    );
    assert_failure(&output, "UID(s) 999 not found in 'INBOX'");
    assert!(!out.exists());
    assert!(!state.commands.iter().any(|c| c.contains("BODY.PEEK[]")));
}

#[test]
fn uid_conflicts_exit_2_without_connecting() {
    for args in [
        vec!["delete", "--uid", "1", "--subject", "hi", "--yes"],
        vec![
            "move",
            "--uid",
            "1",
            "--dest",
            "Archive",
            "--all-folders",
            "--yes",
        ],
        vec!["mark", "--uid", "1", "--read", "--limit", "1", "--yes"],
        vec!["export", "--uid", "1", "--unseen", "--yes"],
    ] {
        let server = Server::start(State::new("IMAP4rev1 MOVE"));
        let dir = tempfile::tempdir().unwrap();
        let output = slashmail(server.port, dir.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: stderr={}",
            stderr(&output)
        );
        assert!(
            server.finish().commands.is_empty(),
            "{args:?} connected to server"
        );
    }
}

#[test]
fn reply_sender_only_with_cc_and_self_bcc_appends_expected_headers_and_receipt() {
    use mailparse::MailHeaderMap;

    let source = b"From: Sender <sender@example.com>\r\n\
To: user@example.com, Other <other@example.com>\r\n\
Cc: Team <team@example.com>\r\n\
Subject: Thread topic\r\n\
Message-ID: <parent@example.com>\r\n\
References: <root@example.com>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Original body";
    let state = State::new("IMAP4rev1 UIDPLUS")
        .mailbox("INBOX", &[Some(10)], &[raw_message(4, source)])
        .special("My Drafts", "\\HasNoChildren \\Drafts");

    let (output, server) = run_with_stdin(
        state,
        &[
            "reply",
            "--sender-only",
            "--cc",
            "manager@example.com",
            "--bcc",
            "user@example.com",
            "--json",
            "4",
        ],
        "Private follow-up",
    );
    assert_success(&output);

    let receipt: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(receipt["folder"], "My Drafts");
    assert_eq!(receipt["uid"], 1);
    assert_eq!(receipt["subject"], "Re: Thread topic");
    assert_eq!(
        receipt["to"],
        serde_json::json!(["Sender <sender@example.com>"])
    );
    assert_eq!(receipt["cc"], serde_json::json!(["manager@example.com"]));
    assert_eq!(receipt["bcc"], serde_json::json!(["user@example.com"]));

    let drafts_idx = server.find("My Drafts").unwrap();
    assert_eq!(server.mailboxes[drafts_idx].messages.len(), 1);
    let parsed = mailparse::parse_mail(&server.mailboxes[drafts_idx].messages[0].raw).unwrap();
    assert_eq!(
        parsed.headers.get_first_value("To").as_deref(),
        Some("Sender <sender@example.com>")
    );
    assert_eq!(
        parsed.headers.get_first_value("Cc").as_deref(),
        Some("manager@example.com")
    );
    assert_eq!(
        parsed.headers.get_first_value("Bcc").as_deref(),
        Some("user@example.com")
    );
    assert_eq!(
        parsed.headers.get_first_value("In-Reply-To").as_deref(),
        Some("<parent@example.com>")
    );
    assert_eq!(
        parsed.headers.get_first_value("References").as_deref(),
        Some("<root@example.com> <parent@example.com>")
    );
}

#[test]
fn reply_invalid_recipient_flag_fails_before_connecting() {
    let state = State::new("IMAP4rev1 UIDPLUS")
        .mailbox("INBOX", &[Some(10)], &[message(1, "Source topic")])
        .special("My Drafts", "\\HasNoChildren \\Drafts");

    let (output, server) =
        run_with_stdin(state, &["reply", "--to", "not-an-email", "1"], "Reply body");
    assert_failure(&output, "Invalid To mailbox");
    assert!(
        server.commands.is_empty(),
        "invalid --to should fail before connecting, got: {:?}",
        server.commands
    );
}

#[test]
fn reply_sender_only_on_self_authored_message_fails_before_append() {
    let source = b"From: user@example.com\r\n\
To: alice@example.com\r\n\
Subject: Sent note\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Original body";
    let state = State::new("IMAP4rev1 UIDPLUS")
        .mailbox("INBOX", &[Some(10)], &[raw_message(4, source)])
        .special("My Drafts", "\\HasNoChildren \\Drafts");

    let (output, server) = run_with_stdin(state, &["reply", "--sender-only", "4"], "Follow-up");
    assert_failure(&output, "Reply has no recipient after excluding the sender");
    assert!(
        !server.commands.iter().any(|c| c.starts_with("APPEND ")),
        "should fail before APPEND, got: {:?}",
        server.commands
    );
    let drafts_idx = server.find("My Drafts").unwrap();
    assert!(server.mailboxes[drafts_idx].messages.is_empty());
}

fn thread_message(
    uid: u32,
    subject: &str,
    date: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> Message {
    let mut raw = format!(
        "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: {subject}\r\n\
         Date: {date}\r\nMessage-ID: <{message_id}>\r\n"
    );
    if let Some(irt) = in_reply_to {
        raw.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    if let Some(refs) = references {
        raw.push_str(&format!("References: {refs}\r\n"));
    }
    raw.push_str(&format!("\r\nBody of {subject}\r\n"));
    raw_message(uid, raw.as_bytes())
}

#[test]
fn search_and_count_unanswered_and_conflict_exit_2() {
    let state = State::new("IMAP4rev1 SORT").mailbox(
        "INBOX",
        &[Some(10)],
        &[
            message(1, "Answered one").answered(),
            message(2, "Open one"),
            message(3, "Open two"),
        ],
    );
    let (output, server) = run(state, &["search", "--unanswered", "--json"]);
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let mut uids: Vec<u64> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uid"].as_u64().unwrap())
        .collect();
    uids.sort_unstable();
    assert_eq!(uids, vec![2, 3]);
    assert!(server.commands.iter().any(|c| c.contains("UNANSWERED")));

    let state = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(10)],
        &[
            message(1, "Answered one").answered(),
            message(2, "Open one"),
            message(3, "Open two"),
        ],
    );
    let (output, server) = run(state, &["count", "--unanswered", "--json"]);
    assert_success(&output);
    let count: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(count["count"], 2);
    assert!(server.commands.iter().any(|c| c.contains("UNANSWERED")));

    let state = State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[]);
    let (output, server) = run(state, &["search", "--answered", "--unanswered"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(server.commands.is_empty());
}

#[test]
fn search_by_message_id_accepts_bare_and_bracketed() {
    let m1 = thread_message(
        1,
        "First",
        "Mon, 1 Apr 2026 10:00:00 +0000",
        "alpha@example.com",
        None,
        None,
    );
    let m2 = thread_message(
        2,
        "Second",
        "Mon, 1 Apr 2026 11:00:00 +0000",
        "beta@example.com",
        None,
        None,
    );
    for arg in ["alpha@example.com", "<alpha@example.com>"] {
        let state =
            State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[m1.clone(), m2.clone()]);
        let (output, server) = run(state, &["search", "--message-id", arg, "--json"]);
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["uid"], 1);
        assert!(server
            .commands
            .iter()
            .any(|c| c == r#"UID SEARCH HEADER Message-ID "<alpha@example.com>""#));
    }
}

#[test]
fn thread_filter_matches_across_commands_and_folders() {
    let root = thread_message(
        1,
        "Topic",
        "Mon, 1 Apr 2026 10:00:00 +0000",
        "root@example.com",
        None,
        None,
    )
    .answered();
    let reply1 = thread_message(
        10,
        "Re: Topic",
        "Mon, 1 Apr 2026 11:00:00 +0000",
        "reply1@example.com",
        Some("<root@example.com>"),
        None,
    );
    let reply2 = thread_message(
        2,
        "Re: Topic",
        "Mon, 1 Apr 2026 12:00:00 +0000",
        "reply2@example.com",
        Some("<reply1@example.com>"),
        Some("<root@example.com>\r\n <reply1@example.com>"),
    );
    let unrelated = thread_message(
        3,
        "Other",
        "Mon, 1 Apr 2026 13:00:00 +0000",
        "other@example.com",
        None,
        None,
    );

    let make_state = || {
        State::new("IMAP4rev1 SORT")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[root.clone(), reply2.clone(), unrelated.clone()],
            )
            .mailbox("Sent", &[Some(20)], std::slice::from_ref(&reply1))
    };

    // Single-folder search matches root + deep reply in INBOX, excluding unrelated.
    let (output, server) = run(
        make_state(),
        &["search", "--thread", "root@example.com", "--json"],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let uids: Vec<u64> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uid"].as_u64().unwrap())
        .collect();
    assert_eq!(uids, vec![2, 1]);
    assert!(server.commands.iter().any(|c| c.contains(
        r#"(OR HEADER Message-ID "<root@example.com>" (OR HEADER In-Reply-To "<root@example.com>" HEADER References "<root@example.com>"))"#
    )));

    // All-folders search pulls all 3 messages across INBOX and Sent.
    let (output, _) = run(
        make_state(),
        &[
            "search",
            "--all-folders",
            "--thread",
            "<root@example.com>",
            "--json",
        ],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);

    // Combined with --unanswered, root is excluded and reply1 + reply2 remain.
    let (output, _) = run(
        make_state(),
        &[
            "search",
            "--all-folders",
            "--thread",
            "root@example.com",
            "--unanswered",
            "--json",
        ],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let mut ids: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["message_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["<reply1@example.com>", "<reply2@example.com>"]);

    // `read --thread -n 10` returns both INBOX messages.
    let (output, _) = run(
        make_state(),
        &["read", "--thread", "root@example.com", "-n", "10", "--json"],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);

    // `count --thread` counts both INBOX messages.
    let (output, _) = run(
        make_state(),
        &["count", "--thread", "root@example.com", "--json"],
    );
    assert_success(&output);
    let count: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(count["count"], 2);
}

#[test]
fn thread_filter_preserves_precedence_with_since_window_narrowing() {
    let now = now_secs();
    let mut msgs = Vec::new();
    for uid in 1..=510_u32 {
        let m = thread_message(
            uid,
            "Thread msg",
            &rfc2822(now, 0),
            &format!("msg-{uid}@example.com"),
            Some("<root@example.com>"),
            None,
        )
        .arrived(now);
        msgs.push(m);
    }
    // Add a newer unrelated message to confirm the OR clause does not leak.
    let unrelated = thread_message(
        511,
        "Unrelated",
        &rfc2822(now + 60, 0),
        "unrelated@example.com",
        None,
        None,
    )
    .arrived(now + 60);
    msgs.push(unrelated);

    let state = State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &msgs);
    let (output, server) = run(
        state,
        &[
            "search",
            "--thread",
            "root@example.com",
            "--unanswered",
            "-n",
            "2",
            "--json",
        ],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let uids: Vec<u64> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uid"].as_u64().unwrap())
        .collect();
    assert_eq!(uids, vec![510, 509]);
    assert!(
        server.commands.iter().any(|c| c.contains(" SINCE ")),
        "expected SINCE window narrowing, got: {:?}",
        server.commands
    );
}

#[test]
fn non_ascii_message_id_and_thread_gate_on_literal_capabilities() {
    let msg = thread_message(
        1,
        "Café",
        "Mon, 1 Apr 2026 10:00:00 +0000",
        "café@example.com",
        None,
        None,
    );

    for caps in ["IMAP4rev1 LITERAL+", "IMAP4rev1 LITERAL-"] {
        let state = State::new(caps).mailbox("INBOX", &[Some(10)], std::slice::from_ref(&msg));
        let (output, _) = run(
            state,
            &["search", "--message-id", "café@example.com", "--json"],
        );
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["uid"], 1);

        let state = State::new(caps).mailbox("INBOX", &[Some(10)], std::slice::from_ref(&msg));
        let (output, _) = run(state, &["search", "--thread", "café@example.com", "--json"]);
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["uid"], 1);
    }

    let state = State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[msg]);
    let (output, server) = run(state, &["search", "--thread", "café@example.com"]);
    assert_failure(&output, "LITERAL+ or LITERAL-");
    assert!(
        !server.commands.iter().any(|c| c.starts_with("UID SEARCH")),
        "must fail before searching: {:?}",
        server.commands
    );
}

#[test]
fn malformed_thread_and_uid_conflicts_exit_2_before_connecting() {
    let state = State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[message(1, "One")]);
    for args in [
        vec!["search", "--message-id", "<>"],
        vec!["search", "--thread", "bad id@example.com"],
        vec!["mark", "--uid", "1", "--unanswered", "--read"],
        vec!["delete", "--uid", "1", "--message-id", "a@b.com"],
        vec![
            "move", "--uid", "1", "--dest", "Archive", "--thread", "a@b.com",
        ],
    ] {
        let state_ref = State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[message(1, "One")]);
        let (output, server) = run(state_ref, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            server.commands.is_empty(),
            "{args:?}: {:?}",
            server.commands
        );
    }
    drop(state);
}

#[test]
fn message_id_filter_verifies_exact_match_before_limit_count_and_delete() {
    let exact = thread_message(
        1,
        "Exact match",
        "Mon, 1 Apr 2026 10:00:00 +0000",
        "abc@example.com",
        None,
        None,
    );
    let upper = thread_message(
        2,
        "Uppercase variant",
        "Mon, 1 Apr 2026 11:00:00 +0000",
        "ABC@example.com",
        None,
        None,
    );
    let comment_raw = b"From: alice@example.com\r\nTo: bob@example.com\r\n\
        Subject: Comment false positive\r\n\
        Date: Mon, 1 Apr 2026 12:00:00 +0000\r\n\
        Message-ID: <other@example.com> (see <abc@example.com>)\r\n\r\nBody\r\n";
    let comment = raw_message(3, comment_raw);
    let encoded_comment_raw = b"From: alice@example.com\r\nTo: bob@example.com\r\n\
        Subject: Encoded paren comment false positive\r\n\
        Date: Mon, 1 Apr 2026 13:00:00 +0000\r\n\
        Message-ID: (note =?UTF-8?Q?=29?= <abc@example.com>) <other@example.com>\r\n\r\nBody\r\n";
    let encoded_comment = raw_message(4, encoded_comment_raw);
    let domain_literal_raw = b"From: alice@example.com\r\nTo: bob@example.com\r\n\
        Subject: Domain literal false positive\r\n\
        Date: Mon, 1 Apr 2026 14:00:00 +0000\r\n\
        Message-ID: <other@[<abc@example.com>]>\r\n\r\nBody\r\n";
    let domain_literal = raw_message(5, domain_literal_raw);
    let obs_comment_raw = b"From: alice@example.com\r\nTo: bob@example.com\r\n\
        Subject: Obsolete local-part comment false positive\r\n\
        Date: Mon, 1 Apr 2026 15:00:00 +0000\r\n\
        Message-ID: <other(see <abc@example.com>)@example.org>\r\n\r\nBody\r\n";
    let obs_comment = raw_message(6, obs_comment_raw);

    // `search --message-id ... -n 1` backfills past newer false positives, both with and without SORT.
    for caps in ["IMAP4rev1 SORT", "IMAP4rev1"] {
        let state = State::new(caps).mailbox(
            "INBOX",
            &[Some(10)],
            &[
                exact.clone(),
                upper.clone(),
                comment.clone(),
                encoded_comment.clone(),
                domain_literal.clone(),
                obs_comment.clone(),
            ],
        );
        let (output, _) = run(
            state,
            &[
                "search",
                "--message-id",
                "abc@example.com",
                "-n",
                "1",
                "--json",
            ],
        );
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1, "{caps}");
        assert_eq!(rows[0]["uid"], 1, "{caps}");
    }

    // `read --message-id` (default -n 1) returns only UID 1.
    let state = State::new("IMAP4rev1 SORT").mailbox(
        "INBOX",
        &[Some(10)],
        &[
            exact.clone(),
            upper.clone(),
            comment.clone(),
            encoded_comment.clone(),
            domain_literal.clone(),
            obs_comment.clone(),
        ],
    );
    let (output, _) = run(
        state,
        &["read", "--message-id", "abc@example.com", "--json"],
    );
    assert_success(&output);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["uid"], 1);

    // `count --message-id` returns 1 in both single-folder and --all-folders modes,
    // and issues a Message-ID-only BODY.PEEK fetch.
    for args in [
        vec!["count", "--message-id", "abc@example.com", "--json"],
        vec![
            "count",
            "--all-folders",
            "--message-id",
            "abc@example.com",
            "--json",
        ],
    ] {
        let state = State::new("IMAP4rev1")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[
                    exact.clone(),
                    upper.clone(),
                    comment.clone(),
                    encoded_comment.clone(),
                    domain_literal.clone(),
                    obs_comment.clone(),
                ],
            )
            .mailbox("Archive", &[Some(20)], std::slice::from_ref(&upper));
        let (output, server) = run(state, &args);
        assert_success(&output);
        let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        let count = json.get("total").or_else(|| json.get("count")).unwrap();
        assert_eq!(count, 1, "{args:?}: {json}");
        let fetches: Vec<&str> = server
            .commands
            .iter()
            .filter(|c| c.starts_with("UID FETCH "))
            .map(String::as_str)
            .collect();
        assert!(!fetches.is_empty(), "{args:?}: {:?}", server.commands);
        for cmd in fetches {
            assert!(
                cmd.contains("(UID BODY.PEEK[HEADER.FIELDS (Message-ID)])"),
                "{cmd}"
            );
            assert!(!cmd.contains("Subject"), "{cmd}");
            assert!(!cmd.contains("FLAGS"), "{cmd}");
            assert!(!cmd.contains("RFC822.SIZE"), "{cmd}");
        }
    }

    // `delete --message-id --yes` moves only UID 1 to Trash, leaving UIDs 2..=6 in INBOX.
    let state = State::new("IMAP4rev1 MOVE")
        .mailbox(
            "INBOX",
            &[Some(10)],
            &[
                exact,
                upper,
                comment,
                encoded_comment,
                domain_literal,
                obs_comment,
            ],
        )
        .mailbox("Trash", &[Some(20)], &[]);
    let (output, server) = run(
        state,
        &["delete", "--message-id", "abc@example.com", "--yes"],
    );
    assert_success(&output);
    assert_eq!(server.uids("Trash"), vec![1]);
    let mut remaining = server.uids("INBOX");
    remaining.sort_unstable();
    assert_eq!(remaining, vec![2, 3, 4, 5, 6]);
}

#[test]
fn read_repeatable_uid_preserves_caller_order_in_one_session_without_marking_seen() {
    let m5 = dated_message(5, "First requested", "Mon, 1 Apr 2026 10:00:00 +0000");
    let m8 = dated_message(8, "Third requested", "Mon, 1 Apr 2026 12:00:00 +0000");
    let m12 = dated_message(12, "Second requested", "Mon, 1 Apr 2026 11:00:00 +0000");
    let m9 = dated_message(9, "Unrequested", "Mon, 1 Apr 2026 13:00:00 +0000");

    for caps in ["IMAP4rev1 SORT", "IMAP4rev1"] {
        let state = State::new(caps).mailbox(
            "INBOX",
            &[Some(10)],
            &[m5.clone(), m8.clone(), m12.clone(), m9.clone()],
        );
        let (output, server) = run(
            state,
            &[
                "read", "--uid", "5", "--uid", "12", "--uid", "5", "--uid", "8", "--json",
            ],
        );
        assert_success(&output);
        let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        let uids: Vec<u64> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uid"].as_u64().unwrap())
            .collect();
        assert_eq!(uids, vec![5, 12, 8], "{caps}");
        assert_eq!(
            server
                .commands
                .iter()
                .filter(|c| c.starts_with("LOGIN "))
                .count(),
            1,
            "{caps}: {:?}",
            server.commands
        );
        assert!(
            server.commands.iter().any(|c| c.starts_with("EXAMINE ")),
            "{caps}: {:?}",
            server.commands
        );
        assert!(
            server.commands.iter().any(|c| c.contains("BODY.PEEK[]")),
            "{caps}: {:?}",
            server.commands
        );
        for uid in [5, 12, 8] {
            assert!(!server.flags("INBOX", uid).0, "UID {uid} must stay unseen");
        }

        // Text output preserves the same first-seen caller order.
        let state = State::new(caps).mailbox(
            "INBOX",
            &[Some(10)],
            &[m5.clone(), m8.clone(), m12.clone(), m9.clone()],
        );
        let (output, _) = run(
            state,
            &[
                "read", "--uid", "5", "--uid", "12", "--uid", "5", "--uid", "8",
            ],
        );
        assert_success(&output);
        let text = stdout(&output);
        let p5 = text.find("First requested").unwrap();
        let p12 = text.find("Second requested").unwrap();
        let p8 = text.find("Third requested").unwrap();
        assert!(p5 < p12 && p12 < p8, "{caps}: {text}");
        assert!(!text.contains("Unrequested"), "{caps}: {text}");
    }
}

#[test]
fn read_repeatable_uid_aborts_before_body_fetch_on_missing_uid_and_conflicts_exit_2() {
    let m5 = message(5, "Present");
    for args in [
        vec!["read", "--uid", "5", "--uid", "999"],
        vec!["read", "--uid", "5", "--uid", "999", "--json"],
    ] {
        let state =
            State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], std::slice::from_ref(&m5));
        let (output, server) = run(state, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains("UID(s) 999 not found in 'INBOX'"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !server.commands.iter().any(|c| c.contains("BODY.PEEK[]")),
            "{args:?}: {:?}",
            server.commands
        );
    }

    for args in [
        vec!["read", "--uid", "0"],
        vec!["read", "--uid", "5", "--all-folders"],
        vec!["read", "--uid", "5", "--limit", "1"],
        vec!["read", "--uid", "5", "-n", "1"],
        vec!["read", "--uid", "5", "--from", "a@b.com"],
        vec!["read", "--uid", "5", "--thread", "a@b.com"],
        vec!["read", "--uid", "5", "--unanswered"],
        vec!["--all-accounts", "read", "--uid", "5"],
    ] {
        let state =
            State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], std::slice::from_ref(&m5));
        let (output, server) = run(state, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            server.commands.is_empty(),
            "{args:?}: {:?}",
            server.commands
        );
    }
}

#[test]
fn read_repeatable_uid_aborts_when_message_vanishes_before_body_fetch() {
    let m5 = message(5, "Still here");
    let m8 = message(8, "Vanished");
    for args in [
        vec!["read", "--uid", "5", "--uid", "8"],
        vec!["read", "--uid", "5", "--uid", "8", "--json"],
    ] {
        let mut state =
            State::new("IMAP4rev1").mailbox("INBOX", &[Some(10)], &[m5.clone(), m8.clone()]);
        // UID 8 is present on the 1st EXAMINE (header search) and expunged before the 2nd (body fetch).
        state.mailboxes[0].vanish.push((2, 8));
        let (output, server) = run(state, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains("Could not fetch body for UID(s) 8 in 'INBOX'"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            server.commands.iter().any(|c| c.contains("BODY.PEEK[]")),
            "{args:?}: {:?}",
            server.commands
        );
    }
}

#[test]
fn all_accounts_partial_failure_returns_healthy_results_and_exits_1() {
    let broken = || {
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .fail("LOGIN ", "auth rejected")
    };
    let healthy = || {
        State::new("IMAP4rev1")
            .mailbox(
                "INBOX",
                &[Some(1)],
                &[dated_message(
                    5,
                    "Healthy hit",
                    "Mon, 1 Apr 2026 10:00:00 +0000",
                )],
            )
            .mailbox(
                "Work",
                &[Some(2)],
                &[dated_message(
                    8,
                    "Work hit",
                    "Mon, 1 Apr 2026 11:00:00 +0000",
                )],
            )
    };

    // search --all-accounts (text & --json): login failure and missing --folder.
    for (args, expected_err) in [
        (vec!["search", "--all-accounts"], "auth rejected"),
        (vec!["search", "--all-accounts", "--json"], "auth rejected"),
        (vec!["search", "--all-accounts", "--folder", "Work"], "Work"),
        (
            vec!["search", "--all-accounts", "--folder", "Work", "--json"],
            "Work",
        ),
    ] {
        let a0 = if args.contains(&"--folder") {
            State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[])
        } else {
            broken()
        };
        let output = run_accounts(vec![a0, healthy()], &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let err = stderr(&output);
        assert!(
            err.contains("a0") && err.contains(expected_err),
            "{args:?}: {err}"
        );
        assert!(
            !err.contains("Account 'a0': Account 'a0':"),
            "{args:?}: {err}"
        );
        assert!(err.contains("1 of 2 accounts failed"), "{args:?}: {err}");
        if args.contains(&"--json") {
            let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
            let arr = rows.as_array().unwrap();
            assert_eq!(arr.len(), 1, "{args:?}: {rows}");
            assert_eq!(arr[0]["account"], "a1");
        } else {
            let text = stdout(&output);
            assert!(text.contains("hit"), "{args:?}: {text}");
        }
    }

    // read --all-accounts (text & --json).
    for json in [false, true] {
        let args = if json {
            vec!["read", "--all-accounts", "--json"]
        } else {
            vec!["read", "--all-accounts"]
        };
        let output = run_accounts(vec![broken(), healthy()], &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let err = stderr(&output);
        assert!(err.contains("a0") && err.contains("auth rejected"), "{err}");
        assert!(!err.contains("Account 'a0': Account 'a0':"), "{err}");
        if json {
            let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
            let arr = rows.as_array().unwrap();
            assert_eq!(arr.len(), 1, "{rows}");
            assert_eq!(arr[0]["account"], "a1");
            assert_eq!(arr[0]["subject"], "Healthy hit");
        } else {
            let text = stdout(&output);
            assert!(text.contains("Healthy hit"), "{text}");
        }
    }

    // count --all-accounts (text & --json, single-folder & --all-folders).
    for all_folders in [false, true] {
        for json in [false, true] {
            let mut args = vec!["count", "--all-accounts"];
            if all_folders {
                args.push("--all-folders");
            }
            if json {
                args.push("--json");
            }
            let output = run_accounts(vec![broken(), healthy()], &args);
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            let err = stderr(&output);
            assert!(
                err.contains("a0") && err.contains("auth rejected"),
                "{args:?}: {err}"
            );
            if json {
                let parsed: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
                let accounts = parsed["accounts"].as_array().unwrap();
                assert_eq!(accounts.len(), 1, "{args:?}: {parsed}");
                assert_eq!(accounts[0]["account"], "a1");
                let expected_total = if all_folders { 2 } else { 1 };
                assert_eq!(parsed["total"], expected_total, "{args:?}: {parsed}");
            } else {
                let text = stdout(&output);
                assert!(
                    text.contains("a1") && !text.contains("a0"),
                    "{args:?}: {text}"
                );
            }
        }
    }

    // status --all-accounts (text & --json).
    for json in [false, true] {
        let args = if json {
            vec!["status", "--all-accounts", "--json"]
        } else {
            vec!["status", "--all-accounts"]
        };
        let output = run_accounts(vec![broken(), healthy()], &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let err = stderr(&output);
        assert!(err.contains("a0") && err.contains("auth rejected"), "{err}");
        if json {
            let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
            let arr = rows.as_array().unwrap();
            assert_eq!(arr.len(), 2, "{rows}");
            assert!(arr.iter().all(|row| row["account"] == "a1"), "{rows}");
        } else {
            let text = stdout(&output);
            assert!(text.contains("a1") && text.contains("Work"), "{text}");
            assert!(!text.contains("a0"), "{text}");
        }
    }
}

#[test]
fn all_accounts_all_failed_prints_empty_stdout_and_reports_every_account() {
    let broken = || {
        State::new("IMAP4rev1")
            .mailbox("INBOX", &[Some(1)], &[])
            .fail("LOGIN ", "auth rejected")
    };
    for cmd in ["search", "read", "count", "status", "quota"] {
        for json in [false, true] {
            let mut args = vec![cmd, "--all-accounts"];
            if json {
                args.push("--json");
            }
            let output = run_accounts(vec![broken(), broken()], &args);
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert!(
                output.stdout.is_empty(),
                "{args:?}: stdout={}",
                stdout(&output)
            );
            let err = stderr(&output);
            assert!(err.contains("a0") && err.contains("a1"), "{args:?}: {err}");
            assert!(err.contains("2 of 2 accounts failed"), "{args:?}: {err}");
        }
    }
}

#[test]
fn read_all_accounts_json_isolates_missing_and_undecodable_bodies_per_account() {
    let healthy = || {
        State::new("IMAP4rev1").mailbox(
            "INBOX",
            &[Some(1)],
            &[dated_message(
                7,
                "Healthy older",
                "Mon, 1 Apr 2026 10:00:00 +0000",
            )],
        )
    };
    let bad_base64 = |uid: u32, date: &str| {
        raw_message(
            uid,
            format!(
                "From: sender@example.com\r\nTo: user@example.com\r\n\
                 Subject: Corrupt body\r\nDate: {date}\r\n\
                 Message-ID: <{uid}@example.com>\r\n\
                 Content-Type: text/plain\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n\
                 %%%invalid%%%\r\n"
            )
            .as_bytes(),
        )
    };

    // Vanished body on a0 (newer message) must not discard healthy a1 (older message).
    let mut vanished = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[dated_message(
            5,
            "Newer vanished",
            "Mon, 1 Apr 2026 12:00:00 +0000",
        )],
    );
    vanished.mailboxes[0].vanish.push((2, 5));
    let output = run_accounts(
        vec![vanished, healthy()],
        &["read", "--all-accounts", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{rows}");
    assert_eq!(arr[0]["account"], "a1");
    assert_eq!(arr[0]["subject"], "Healthy older");
    let err = stderr(&output);
    assert!(
        err.contains("Account 'a0': Could not fetch body for UID 5"),
        "{err}"
    );
    assert!(err.contains("1 of 2 accounts failed"), "{err}");

    // Undecodable base64 MIME body on a0 must not discard healthy a1.
    let corrupt = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[bad_base64(5, "Mon, 1 Apr 2026 12:00:00 +0000")],
    );
    let output = run_accounts(
        vec![corrupt, healthy()],
        &["read", "--all-accounts", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{rows}");
    assert_eq!(arr[0]["account"], "a1");
    assert_eq!(arr[0]["subject"], "Healthy older");
    let err = stderr(&output);
    assert!(
        err.contains("Account 'a0': Failed to decode body of message UID 5"),
        "{err}"
    );
    assert!(err.contains("1 of 2 accounts failed"), "{err}");

    // Older corrupt message excluded by default --limit 1 must not fail the run.
    let newer_healthy = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[dated_message(
            5,
            "Newest healthy",
            "Mon, 1 Apr 2026 12:00:00 +0000",
        )],
    );
    let older_corrupt = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[bad_base64(9, "Mon, 1 Apr 2026 10:00:00 +0000")],
    );
    let output = run_accounts(
        vec![newer_healthy, older_corrupt],
        &["read", "--all-accounts", "--json"],
    );
    assert_success(&output);
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{rows}");
    assert_eq!(arr[0]["account"], "a0");
    assert_eq!(arr[0]["subject"], "Newest healthy");

    // Unselected 3rd-newest corrupt message on a0 must not fail --limit 2 or drop a0's healthy message.
    let a0_mixed = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[
            dated_message(5, "First healthy", "Mon, 1 Apr 2026 12:00:00 +0000"),
            bad_base64(4, "Mon, 1 Apr 2026 09:00:00 +0000"),
        ],
    );
    let a1_second = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[dated_message(
            7,
            "Second healthy",
            "Mon, 1 Apr 2026 11:00:00 +0000",
        )],
    );
    let output = run_accounts(
        vec![a0_mixed, a1_second],
        &["read", "--all-accounts", "--limit", "2", "--json"],
    );
    assert_success(&output);
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 2, "{rows}");
    assert_eq!(arr[0]["account"], "a0");
    assert_eq!(arr[0]["uid"], 5);
    assert_eq!(arr[1]["account"], "a1");
    assert_eq!(arr[1]["uid"], 7);

    // Selected 2nd corrupt message on a0 drops a0's earlier valid message and backfills from a1.
    let a0_second_corrupt = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[
            dated_message(5, "First valid", "Mon, 1 Apr 2026 12:00:00 +0000"),
            bad_base64(4, "Mon, 1 Apr 2026 11:00:00 +0000"),
        ],
    );
    let a1_third = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[dated_message(
            7,
            "Third healthy",
            "Mon, 1 Apr 2026 10:00:00 +0000",
        )],
    );
    let output = run_accounts(
        vec![a0_second_corrupt, a1_third],
        &["read", "--all-accounts", "--limit", "2", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{rows}");
    assert_eq!(arr[0]["account"], "a1");
    assert_eq!(arr[0]["uid"], 7);
    let err = stderr(&output);
    assert!(
        err.contains("Account 'a0': Failed to decode body of message UID 4"),
        "{err}"
    );
    assert!(err.contains("1 of 2 accounts failed"), "{err}");

    // Both accounts with failing bodies emit empty stdout and report every account.
    let corrupt0 = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[bad_base64(5, "Mon, 1 Apr 2026 12:00:00 +0000")],
    );
    let mut vanished1 = State::new("IMAP4rev1").mailbox(
        "INBOX",
        &[Some(1)],
        &[dated_message(
            8,
            "Vanished too",
            "Mon, 1 Apr 2026 11:00:00 +0000",
        )],
    );
    vanished1.mailboxes[0].vanish.push((2, 8));
    let output = run_accounts(
        vec![corrupt0, vanished1],
        &["read", "--all-accounts", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    let err = stderr(&output);
    assert!(err.contains("a0") && err.contains("a1"), "{err}");
    assert!(err.contains("2 of 2 accounts failed"), "{err}");
}

#[test]
fn timeout_flag_and_config_abort_stalled_imap_server_promptly() {
    let start_stalled = |expected_accepts: usize| {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
            let mut streams = Vec::with_capacity(expected_accepts);
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed)
                && std::time::Instant::now() < deadline
            {
                if streams.len() < expected_accepts {
                    match listener.accept() {
                        Ok((stream, _)) => streams.push(stream),
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            streams.len()
        });
        (port, stop, handle)
    };

    // Case 1: CLI --timeout 1 on legacy --no-config aborts stalled greeting promptly.
    let (stalled_port, stop, handle) = start_stalled(1);
    let started = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .args([
            "--no-config",
            "--host",
            "127.0.0.1",
            "--port",
            &stalled_port.to_string(),
            "--user",
            "user@example.com",
            "--timeout",
            "1",
            "status",
        ])
        .env("SLASHMAIL_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let accepted = handle.join().unwrap();
    assert_eq!(accepted, 1);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "expected prompt timeout, took {elapsed:?}"
    );
    let err = stderr(&output);
    assert!(
        err.to_ascii_lowercase().contains("greeting")
            || err.to_ascii_lowercase().contains("timed out"),
        "{err}"
    );

    // Case 2: Config timeout = 1 on --all-accounts with stalled a0 and healthy a1.
    let (stalled_port, stop, handle) = start_stalled(1);
    let healthy = Server::start(State::new("IMAP4rev1").mailbox("INBOX", &[Some(1)], &[]));
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "timeout = 1\n\n\
             [[accounts]]\nname = \"a0\"\nhost = \"127.0.0.1\"\nport = {stalled_port}\n\
             user = \"user@example.com\"\npass_env = \"SCRIPTED_PASS\"\n\n\
             [[accounts]]\nname = \"a1\"\nhost = \"127.0.0.1\"\nport = {}\n\
             user = \"user@example.com\"\npass_env = \"SCRIPTED_PASS\"\n",
            healthy.port
        ),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir.path())
        .arg("--config")
        .arg(&config_path)
        .args(["status", "--all-accounts"])
        .env("SCRIPTED_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .env_remove("SLASHMAIL_PASS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let accepted = handle.join().unwrap();
    healthy.finish();
    assert_eq!(accepted, 1);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "expected prompt timeout, took {elapsed:?}"
    );
    assert!(stdout(&output).contains("a1"), "{}", stdout(&output));
    let err = stderr(&output);
    assert!(
        err.contains("a0")
            && (err.to_ascii_lowercase().contains("greeting")
                || err.to_ascii_lowercase().contains("timed out")),
        "{err}"
    );
    assert!(err.contains("1 of 2 accounts failed"), "{err}");

    // Case 3: Out-of-range --timeout values fail at parse time (exit 2) before connecting.
    for bad in ["0", "86401"] {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .args(["--no-config", "--timeout", bad, "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "--timeout {bad}");
    }
}

fn run_named_account_in(
    state: State,
    dir: &Path,
    account_name: &str,
    args: &[&str],
) -> (Output, State) {
    let server = Server::start(state);
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[[accounts]]\nname = \"{account_name}\"\nhost = \"127.0.0.1\"\nport = {}\ntls = false\nuser = \"user@example.com\"\npass_env = \"SCRIPTED_PASS\"\n",
            server.port
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
        .current_dir(dir)
        .arg("--config")
        .arg(&config)
        .args(args)
        .env("SCRIPTED_PASS", "secret")
        .env_remove("SLASHMAIL_USER")
        .env_remove("SLASHMAIL_PASS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (output, server.finish())
}

#[test]
fn action_json_rejects_missing_confirmation_before_io() {
    for args in [
        vec!["--no-config", "delete", "--json"],
        vec!["--no-config", "move", "--dest", "Archive", "--json"],
        vec!["--no-config", "mark", "--read", "--json"],
        vec!["--no-config", "export", "--json"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout for {args:?}: {}",
            stdout(&output)
        );
        assert!(
            stderr(&output).contains("--json requires --yes or --dry-run"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn delete_move_and_mark_json_receipts_cover_dry_run_apply_vanished_utf7_and_errors() {
    let base_state = || {
        State::new("IMAP4rev1 MOVE")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[
                    message(1, "First"),
                    message(2, "Second"),
                    message(3, "Third"),
                ],
            )
            .mailbox("Caf&AOk-", &[Some(20)], &[message(5, "In cafe")])
            .special("Trash", "\\Trash")
    };

    // delete --dry-run --json (unnamed account omits "account", raw UTF-7 folder).
    let (output, state) = run(
        base_state(),
        &["delete", "-f", "Caf&AOk-", "--dry-run", "--json"],
    );
    assert_success(&output);
    assert!(mutations(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json.as_object().unwrap().contains_key("account"));
    assert_eq!(json["action"], "delete");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["destination"], "Trash");
    assert_eq!(json["matched"], 1);
    assert_eq!(json["moved"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(
        json["messages"],
        serde_json::json!([{"folder": "Caf&AOk-", "uid": 5}])
    );

    // delete --yes --json with vanished UID and named account.
    let dir = tempfile::tempdir().unwrap();
    let mut vanished = base_state();
    vanished.mailboxes[0].vanish.push((2, 2));
    let (output, state) = run_named_account_in(
        vanished,
        dir.path(),
        "work",
        &["delete", "--subject", "First", "--yes", "--json"],
    );
    assert_success(&output);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "Trash""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "delete");
    assert_eq!(json["account"], "work");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["destination"], "Trash");
    assert_eq!(json["matched"], 1);
    assert_eq!(json["moved"], 1);
    assert_eq!(json["vanished"], 0);
    assert_eq!(
        json["messages"],
        serde_json::json!([{"folder": "INBOX", "uid": 1}])
    );

    let mut vanished_multi = base_state();
    vanished_multi.mailboxes[0].vanish.push((2, 2));
    let (output, _) = run(vanished_multi, &["delete", "--yes", "--json"]);
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["matched"], 3);
    assert_eq!(json["moved"], 2);
    assert_eq!(json["vanished"], 1);
    assert_eq!(
        json["messages"],
        serde_json::json!([
            {"folder": "INBOX", "uid": 3},
            {"folder": "INBOX", "uid": 1}
        ])
    );

    // delete zero matches emits valid 0-count receipt.
    let (output, _) = run(
        base_state(),
        &["delete", "--subject", "nomatch", "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "delete");
    assert_eq!(json["destination"], "Trash");
    assert_eq!(json["matched"], 0);
    assert_eq!(json["moved"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["messages"], serde_json::json!([]));

    // delete missing --uid exits 1 with empty stdout and sanitized stderr.
    let (output, _) = run(base_state(), &["delete", "--uid", "99", "--yes", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(stderr(&output).contains("99"), "{}", stderr(&output));

    // move --dry-run --json and --yes --json preserve raw UTF-7 destination.
    let (output, state) = run(
        base_state(),
        &["move", "--dest", "Caf&AOk-", "--dry-run", "--json"],
    );
    assert_success(&output);
    assert!(mutations(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "move");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["destination"], "Caf&AOk-");
    assert_eq!(json["matched"], 3);
    assert_eq!(json["moved"], 0);
    assert_eq!(json["vanished"], 0);

    let mut vanished_move = base_state();
    vanished_move.mailboxes[0].vanish.push((2, 3));
    let (output, _) = run(
        vanished_move,
        &["move", "--dest", "Caf&AOk-", "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "move");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["destination"], "Caf&AOk-");
    assert_eq!(json["matched"], 3);
    assert_eq!(json["moved"], 2);
    assert_eq!(json["vanished"], 1);
    assert_eq!(
        json["messages"],
        serde_json::json!([
            {"folder": "INBOX", "uid": 2},
            {"folder": "INBOX", "uid": 1}
        ])
    );

    // mark --dry-run --json emits canonical flags and performs no STORE.
    let (output, state) = run(
        base_state(),
        &["mark", "--read", "--set-flagged", "--dry-run", "--json"],
    );
    assert_success(&output);
    assert!(mutations(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json.as_object().unwrap().contains_key("account"));
    assert_eq!(json["action"], "mark");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["flags"], serde_json::json!(["read", "flagged"]));
    assert_eq!(json["matched"], 3);
    assert_eq!(json["updated"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["messages"].as_array().unwrap().len(), 3);

    // mark --yes --json with vanished UID and named account.
    let mut vanished_mark = base_state();
    vanished_mark.mailboxes[0].vanish.push((2, 1));
    let (output, _) = run_named_account_in(
        vanished_mark,
        dir.path(),
        "work",
        &["mark", "--unread", "--clear-flagged", "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "mark");
    assert_eq!(json["account"], "work");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["flags"], serde_json::json!(["unread", "unflagged"]));
    assert_eq!(json["matched"], 3);
    assert_eq!(json["updated"], 2);
    assert_eq!(json["vanished"], 1);
    assert_eq!(
        json["messages"],
        serde_json::json!([
            {"folder": "INBOX", "uid": 3},
            {"folder": "INBOX", "uid": 2}
        ])
    );

    // mark zero matches emits valid 0-count receipt.
    let (output, _) = run(
        base_state(),
        &["mark", "--read", "--subject", "nomatch", "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "mark");
    assert_eq!(json["flags"], serde_json::json!(["read"]));
    assert_eq!(json["matched"], 0);
    assert_eq!(json["updated"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["messages"], serde_json::json!([]));
}

#[test]
fn export_json_receipts_cover_planned_exported_skipped_conflict_force_vanished_and_zero() {
    let base_state = || {
        State::new("IMAP4rev1")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[message(1, "First"), message(2, "Second")],
            )
            .mailbox("Caf&AOk-", &[Some(20)], &[message(5, "In cafe")])
    };
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("out");
    let out_str = out_dir.to_str().unwrap();

    // --dry-run --json creates nothing and emits status: "planned".
    let (output, _) = run_in(
        base_state(),
        dir.path(),
        &[
            "export",
            "-f",
            "Caf&AOk-",
            "-o",
            out_str,
            "--dry-run",
            "--json",
        ],
    );
    assert_success(&output);
    assert!(!out_dir.exists());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json.as_object().unwrap().contains_key("account"));
    assert_eq!(json["action"], "export");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["output_dir"], out_str);
    assert_eq!(json["force"], false);
    assert_eq!(json["matched"], 1);
    assert_eq!(json["exported"], 0);
    assert_eq!(json["skipped"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["files"][0]["folder"], "Caf&AOk-");
    assert_eq!(json["files"][0]["uid"], 5);
    assert_eq!(json["files"][0]["status"], "planned");
    let planned_path = json["files"][0]["path"].as_str().unwrap().to_string();
    let expected_file = format!(
        "{}_5.eml",
        slashmail::export::encode_folder_name("Caf&AOk-")
    );
    assert!(planned_path.ends_with(&expected_file), "{planned_path}");

    // --yes --json exports and emits status: "exported".
    let (output, _) = run_named_account_in(
        base_state(),
        dir.path(),
        "personal",
        &["export", "-f", "Caf&AOk-", "-o", out_str, "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["account"], "personal");
    assert_eq!(json["action"], "export");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["force"], false);
    assert_eq!(json["matched"], 1);
    assert_eq!(json["exported"], 1);
    assert_eq!(json["skipped"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["files"][0]["status"], "exported");
    assert_eq!(json["files"][0]["path"], planned_path);

    // Re-running emits status: "skipped".
    let (output, _) = run_in(
        base_state(),
        dir.path(),
        &["export", "-f", "Caf&AOk-", "-o", out_str, "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["matched"], 1);
    assert_eq!(json["exported"], 0);
    assert_eq!(json["skipped"], 1);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["files"][0]["status"], "skipped");

    // Conflicting existing file without --force exits 1 with empty stdout.
    std::fs::write(
        &planned_path,
        b"Message-ID: <other@example.com>\r\n\r\nother",
    )
    .unwrap();
    let (output, _) = run_in(
        base_state(),
        dir.path(),
        &["export", "-f", "Caf&AOk-", "-o", out_str, "--yes", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("different message"),
        "{}",
        stderr(&output)
    );

    // --force overwrites and emits status: "exported".
    let (output, _) = run_in(
        base_state(),
        dir.path(),
        &[
            "export", "-f", "Caf&AOk-", "-o", out_str, "--force", "--yes", "--json",
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["force"], true);
    assert_eq!(json["exported"], 1);
    assert_eq!(json["skipped"], 0);
    assert_eq!(json["files"][0]["status"], "exported");

    // Vanished message during export reports vanished count and omits it from files.
    let mut vanished = base_state();
    vanished.mailboxes[0].vanish.push((2, 2));
    let (output, _) = run_in(
        vanished,
        dir.path(),
        &["export", "-o", out_str, "--yes", "--json"],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["matched"], 2);
    assert_eq!(json["exported"], 1);
    assert_eq!(json["skipped"], 0);
    assert_eq!(json["vanished"], 1);
    assert_eq!(json["files"].as_array().unwrap().len(), 1);
    assert_eq!(json["files"][0]["uid"], 1);
    assert_eq!(json["files"][0]["status"], "exported");

    // Zero matches emits valid 0-count receipt.
    let (output, _) = run_in(
        base_state(),
        dir.path(),
        &[
            "export",
            "--subject",
            "nomatch",
            "-o",
            out_str,
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "export");
    assert_eq!(json["matched"], 0);
    assert_eq!(json["exported"], 0);
    assert_eq!(json["skipped"], 0);
    assert_eq!(json["vanished"], 0);
    assert_eq!(json["files"], serde_json::json!([]));
}

#[test]
fn attachments_save_json_receipts_cover_dry_run_save_zero_collision_and_listing() {
    let raw_with_attachments = b"From: sender@example.com\r\n\
                To: user@example.com\r\n\
                Subject: Two attachments\r\n\
                Date: Mon, 1 Apr 2026 10:00:00 +0000\r\n\
                Message-ID: <att-json@example.com>\r\n\
                MIME-Version: 1.0\r\n\
                Content-Type: multipart/mixed; boundary=b1\r\n\r\n\
                --b1\r\n\
                Content-Type: text/plain\r\n\r\n\
                Hello\r\n\
                --b1\r\n\
                Content-Type: text/plain\r\n\
                Content-Disposition: attachment; filename=\"dup.txt\"\r\n\r\n\
                first\r\n\
                --b1\r\n\
                Content-Type: text/plain\r\n\
                Content-Disposition: attachment; filename=\"dup.txt\"\r\n\r\n\
                second!!\r\n\
                --b1--\r\n";
    let raw_plain = b"From: sender@example.com\r\n\
                To: user@example.com\r\n\
                Subject: No attachments\r\n\
                Date: Mon, 1 Apr 2026 10:00:00 +0000\r\n\
                Message-ID: <no-att@example.com>\r\n\
                MIME-Version: 1.0\r\n\
                Content-Type: text/plain\r\n\r\n\
                Just text\r\n";
    let state = || {
        State::new("IMAP4rev1").mailbox(
            "Caf&AOk-",
            &[Some(1)],
            &[
                raw_message(4, raw_with_attachments),
                raw_message(5, raw_plain),
            ],
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("atts");
    let out_str = out_dir.to_str().unwrap();

    // --save --dry-run --json creates nothing and emits planned files.
    let (output, _) = run_in(
        state(),
        dir.path(),
        &[
            "attachments",
            "-f",
            "Caf&AOk-",
            "4",
            "--save",
            "--dry-run",
            "--json",
            "-o",
            out_str,
        ],
    );
    assert_success(&output);
    assert!(!out_dir.exists());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json.as_object().unwrap().contains_key("account"));
    assert_eq!(json["action"], "save_attachments");
    assert_eq!(json["folder"], "Caf&AOk-");
    assert_eq!(json["uid"], 4);
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["output_dir"], out_str);
    assert_eq!(json["force"], false);
    assert_eq!(json["saved"], 0);
    assert_eq!(json["files"].as_array().unwrap().len(), 2);
    assert_eq!(json["files"][0]["part"], "2");
    assert_eq!(json["files"][0]["filename"], "dup.txt");
    assert_eq!(json["files"][0]["size"], 5);
    assert_eq!(json["files"][1]["part"], "3");
    assert_eq!(json["files"][1]["filename"], "dup.txt");
    assert_eq!(json["files"][1]["size"], 8);
    assert_ne!(json["files"][0]["path"], json["files"][1]["path"]);

    // --save --json with named account saves files and emits receipt.
    let (output, _) = run_named_account_in(
        state(),
        dir.path(),
        "work",
        &[
            "attachments",
            "-f",
            "Caf&AOk-",
            "4",
            "--save",
            "--json",
            "--part",
            "3",
            "--part",
            "2",
            "-o",
            out_str,
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["account"], "work");
    assert_eq!(json["action"], "save_attachments");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["force"], false);
    assert_eq!(json["saved"], 2);
    assert_eq!(json["files"][0]["part"], "3");
    assert_eq!(json["files"][0]["size"], 8);
    assert_eq!(json["files"][1]["part"], "2");
    assert_eq!(json["files"][1]["size"], 5);

    // Collision without --force exits 1 with empty stdout.
    let (output, _) = run_in(
        state(),
        dir.path(),
        &[
            "attachments",
            "-f",
            "Caf&AOk-",
            "4",
            "--save",
            "--json",
            "-o",
            out_str,
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("already exists"),
        "{}",
        stderr(&output)
    );

    // --force replaces and reports force: true.
    let (output, _) = run_in(
        state(),
        dir.path(),
        &[
            "attachments",
            "-f",
            "Caf&AOk-",
            "4",
            "--save",
            "--force",
            "--json",
            "-o",
            out_str,
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["force"], true);
    assert_eq!(json["saved"], 2);

    // Zero attachments on --save --json emits valid empty receipt.
    let (output, _) = run_in(
        state(),
        dir.path(),
        &[
            "attachments",
            "-f",
            "Caf&AOk-",
            "5",
            "--save",
            "--json",
            "-o",
            out_str,
        ],
    );
    assert_success(&output);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["action"], "save_attachments");
    assert_eq!(json["folder"], "Caf&AOk-");
    assert_eq!(json["uid"], 5);
    assert_eq!(json["saved"], 0);
    assert_eq!(json["files"], serde_json::json!([]));

    // Listing --json without --save still returns a JSON array unchanged.
    let (output, _) = run_in(
        state(),
        dir.path(),
        &["attachments", "-f", "Caf&AOk-", "4", "--json"],
    );
    assert_success(&output);
    let listing: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let rows = listing.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["part"], "2");
    assert_eq!(rows[0]["filename"], "dup.txt");
    assert_eq!(rows[0]["content_type"], "text/plain");
    assert_eq!(rows[0]["size"], 5);
}

#[cfg(unix)]
#[test]
fn action_json_rejects_non_utf8_output_dir_before_io() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = tempfile::tempdir().unwrap();
    let bad_dir = dir
        .path()
        .join(OsString::from_vec(vec![b'o', b'u', b't', 0xff]));
    let bad_os = bad_dir.as_os_str();

    let cases: [Vec<OsString>; 4] = [
        vec!["--no-config", "export", "--yes", "--json", "-o"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(bad_os.to_os_string()))
            .collect(),
        vec!["--no-config", "export", "--dry-run", "--json", "-o"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(bad_os.to_os_string()))
            .collect(),
        vec!["--no-config", "attachments", "1", "--save", "--json", "-o"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(bad_os.to_os_string()))
            .collect(),
        vec![
            "--no-config",
            "attachments",
            "1",
            "--save",
            "--dry-run",
            "--json",
            "-o",
        ]
        .into_iter()
        .map(OsString::from)
        .chain(std::iter::once(bad_os.to_os_string()))
        .collect(),
    ];

    for args in &cases {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout for {args:?}: {}",
            stdout(&output)
        );
        assert!(
            stderr(&output).contains("UTF-8"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(!bad_dir.exists(), "must not create {bad_dir:?}");
    }
}

#[test]
fn folder_create_covers_validation_dry_run_apply_existing_if_not_exists_utf7_and_utf8_accept() {
    // Pre-I/O validation (exit 2, empty stdout).
    for args in [
        vec!["--no-config", "folder", "create", ""],
        vec!["--no-config", "folder", "create", "Bad\r\nName"],
        vec!["--no-config", "--all-accounts", "folder", "create", "Foo"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_slashmail"))
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {}", stdout(&output));
    }

    let base_state = || {
        State::new("IMAP4rev1 LITERAL+")
            .mailbox("INBOX", &[Some(1)], &[])
            .mailbox("Caf&AOk-", &[Some(2)], &[])
    };
    let creates = |commands: &[String]| -> Vec<String> {
        commands
            .iter()
            .filter(|c| c.starts_with("CREATE "))
            .cloned()
            .collect()
    };

    // --dry-run (JSON and text) sends no CREATE and omits unnamed account.
    let (output, state) = run(
        base_state(),
        &["folder", "create", "Archive", "--dry-run", "--json"],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json.as_object().unwrap().contains_key("account"));
    assert_eq!(json["action"], "create_folder");
    assert_eq!(json["folder"], "Archive");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["created"], false);

    let (output, state) = run(base_state(), &["folder", "create", "Archive", "--dry-run"]);
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    assert!(stdout(&output).contains("Dry run: would create folder 'Archive'."));

    // Apply with named account sends CREATE and lists the created mailbox.
    let dir = tempfile::tempdir().unwrap();
    let (output, state) = run_named_account_in(
        base_state(),
        dir.path(),
        "work",
        &["folder", "create", "Projects/2026", "--json"],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Projects/2026""#]);
    assert!(state.find("Projects/2026").is_some());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["account"], "work");
    assert_eq!(json["action"], "create_folder");
    assert_eq!(json["folder"], "Projects/2026");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["created"], true);

    // Already exists (matching decoded form against listed UTF-7) errors with/without --dry-run.
    for extra in [&[][..], &["--dry-run"][..]] {
        let mut args = vec!["folder", "create", "Café", "--json"];
        args.extend_from_slice(extra);
        let (output, state) = run(base_state(), &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {}", stdout(&output));
        assert!(
            stderr(&output).contains("already exists"),
            "{}",
            stderr(&output)
        );
        assert!(creates(&state.commands).is_empty());
    }

    // --if-not-exists succeeds with created: false and no CREATE.
    let (output, state) = run(
        base_state(),
        &["folder", "create", "Café", "--if-not-exists", "--json"],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "Caf&AOk-");
    assert_eq!(json["dry_run"], false);
    assert_eq!(json["created"], false);

    // RFC 3501 encodes non-ASCII and literal '&' to modified UTF-7.
    let (output, state) = run(base_state(), &["folder", "create", "R&D", "--json"]);
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "R&-D""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "R&-D");
    assert_eq!(json["created"], true);

    let (output, state) = run(base_state(), &["folder", "create", "Théâtre", "--json"]);
    assert_success(&output);
    let expected = slashmail::utf7::encode("Théâtre");
    assert_eq!(
        creates(&state.commands),
        [format!(r#"CREATE "{expected}""#)]
    );
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], expected);
    assert_eq!(json["created"], true);

    // RFC 6855 UTF8=ACCEPT sends raw UTF-8 directly.
    let utf8_state =
        State::new("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+").mailbox("INBOX", &[Some(1)], &[]);
    let (output, state) = run(utf8_state, &["folder", "create", "Théâtre", "--json"]);
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Théâtre""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "Théâtre");
    assert_eq!(json["created"], true);

    // Server NO error surfaces sanitized on stderr, empty stdout, exit 1.
    let mut failing = base_state();
    failing.fail.push((
        "CREATE ".to_string(),
        "namespace\x1b[31m denied".to_string(),
    ));
    let (output, _) = run(failing, &["folder", "create", "Forbidden", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", stdout(&output));
    assert!(!stderr(&output).contains('\x1b'));
    assert!(stderr(&output).contains("denied"), "{}", stderr(&output));
}

#[test]
fn move_create_dest_covers_safety_existing_apply_vanished_utf7_and_utf8_accept() {
    let base_state = || {
        State::new("IMAP4rev1 MOVE LITERAL+")
            .mailbox(
                "INBOX",
                &[Some(10)],
                &[message(1, "First"), message(2, "Second")],
            )
            .mailbox("Existing", &[Some(20)], &[])
            .special("Container", "\\Noselect")
    };
    let creates = |commands: &[String]| -> Vec<String> {
        commands
            .iter()
            .filter(|c| c.starts_with("CREATE "))
            .cloned()
            .collect()
    };

    // --dry-run (JSON and text) skips CREATE and omits created_destination.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "NewFolder",
            "--create-dest",
            "--dry-run",
            "--json",
        ],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    assert!(mutations(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json
        .as_object()
        .unwrap()
        .contains_key("created_destination"));
    assert_eq!(json["destination"], "NewFolder");
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["matched"], 2);
    assert_eq!(json["moved"], 0);

    let (output, state) = run(
        base_state(),
        &["move", "--dest", "NewFolder", "--create-dest", "--dry-run"],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    assert!(stdout(&output).contains("(would create folder)"));

    // 0 matching messages skips CREATE.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "NewFolder",
            "--create-dest",
            "--subject",
            "nomatch",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json
        .as_object()
        .unwrap()
        .contains_key("created_destination"));
    assert_eq!(json["destination"], "NewFolder");
    assert_eq!(json["matched"], 0);
    assert_eq!(json["moved"], 0);

    // Missing --uid aborts before CREATE.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "NewFolder",
            "--create-dest",
            "--uid",
            "99",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(creates(&state.commands).is_empty());

    // Non-TTY prompt failure without --yes/--dry-run skips CREATE.
    // Detach from any controlling terminal/console so inquire cannot read `/dev/tty` or `CONIN$`.
    let (output, state) = {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(base_state());
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_slashmail"));
        cmd.current_dir(dir.path())
            .arg("--config")
            .arg(&config)
            .args(["--host", "127.0.0.1", "--port", &server.port.to_string()])
            .args(["-u", "user@example.com"])
            .args(["move", "--dest", "NewFolder", "--create-dest"])
            .env("SLASHMAIL_PASS", "secret")
            .env_remove("SLASHMAIL_USER")
            .stdin(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            cmd.creation_flags(DETACHED_PROCESS);
        }
        let output = cmd.output().unwrap();
        (output, server.finish())
    };
    assert_eq!(output.status.code(), Some(1));
    assert!(creates(&state.commands).is_empty());
    assert!(mutations(&state.commands).is_empty());

    // Existing \Noselect container fails without CREATE or MOVE.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "Container",
            "--create-dest",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(stderr(&output).contains("not selectable"));
    assert!(creates(&state.commands).is_empty());
    assert!(mutations(&state.commands).is_empty());

    // Existing selectable destination moves without CREATE and omits created_destination.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "Existing",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert!(!json
        .as_object()
        .unwrap()
        .contains_key("created_destination"));
    assert_eq!(json["destination"], "Existing");
    assert_eq!(json["moved"], 1);

    // Apply creates missing destination, re-lists it, moves messages, and sets created_destination: true.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "NewFolder",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "NewFolder""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "NewFolder""#]);
    assert_eq!(state.uids("NewFolder"), [1]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["created_destination"], true);
    assert_eq!(json["destination"], "NewFolder");
    assert_eq!(json["matched"], 1);
    assert_eq!(json["moved"], 1);
    assert_eq!(json["vanished"], 0);

    // All matched UIDs vanishing after CREATE reports created_destination: true, moved: 0.
    let mut vanished = base_state();
    vanished.mailboxes[0].vanish.push((2, 1));
    let (output, state) = run(
        vanished,
        &[
            "move",
            "--dest",
            "CreatedEmpty",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "CreatedEmpty""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["created_destination"], true);
    assert_eq!(json["matched"], 1);
    assert_eq!(json["moved"], 0);
    assert_eq!(json["vanished"], 1);

    // Non-ASCII destination under RFC 3501 encodes to modified UTF-7.
    let (output, state) = run(
        base_state(),
        &[
            "move",
            "--dest",
            "Café",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Caf&AOk-""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "Caf&AOk-""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["destination"], "Caf&AOk-");
    assert_eq!(json["created_destination"], true);

    // Non-ASCII destination under UTF8=ACCEPT uses UTF-8 verbatim.
    let utf8_state = State::new("IMAP4rev1 MOVE ENABLE UTF8=ACCEPT LITERAL+").mailbox(
        "INBOX",
        &[Some(10)],
        &[message(1, "First")],
    );
    let (output, state) = run(
        utf8_state,
        &[
            "move",
            "--dest",
            "Café",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Café""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "Café""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["destination"], "Café");
    assert_eq!(json["created_destination"], true);
}

#[test]
fn folder_create_and_move_create_dest_handle_vet_edge_cases() {
    let creates = |commands: &[String]| -> Vec<String> {
        commands
            .iter()
            .filter(|c| c.starts_with("CREATE "))
            .cloned()
            .collect()
    };

    // #1: Post-CREATE verification never double-encodes `R&-D` into `R&--D`.
    let mut double_enc_state = State::new("IMAP4rev1 MOVE LITERAL+")
        .mailbox("INBOX", &[Some(10)], &[message(1, "First")])
        .mailbox("R&--D", &[Some(20)], &[]);
    double_enc_state.unlisted_creates = true;
    let (output, state) = run(
        double_enc_state,
        &[
            "move",
            "--dest",
            "R&-D",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("did not list it"),
        "{}",
        stderr(&output)
    );
    assert_eq!(creates(&state.commands), [r#"CREATE "R&-D""#]);
    assert!(mutations(&state.commands).is_empty());
    assert!(state.uids("R&--D").is_empty());

    let mut double_enc_create = State::new("IMAP4rev1 LITERAL+")
        .mailbox("INBOX", &[Some(10)], &[])
        .mailbox("R&--D", &[Some(20)], &[]);
    double_enc_create.unlisted_creates = true;
    let (output, state) = run(double_enc_create, &["folder", "create", "R&-D", "--json"]);
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "R&-D""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "R&-D");
    assert_eq!(json["created"], true);

    // #2: Quoted UTF-8 LIST responses work for both folder create and move --create-dest.
    let mut quoted_create =
        State::new("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+").mailbox("INBOX", &[Some(1)], &[]);
    quoted_create.quote_utf8_list = true;
    let (output, state) = run(quoted_create, &["folder", "create", "Théâtre", "--json"]);
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Théâtre""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "Théâtre");
    assert_eq!(json["created"], true);

    let mut quoted_move = State::new("IMAP4rev1 MOVE ENABLE UTF8=ACCEPT LITERAL+").mailbox(
        "INBOX",
        &[Some(10)],
        &[message(1, "First")],
    );
    quoted_move.quote_utf8_list = true;
    let (output, state) = run(
        quoted_move,
        &[
            "move",
            "--dest",
            "Café",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Café""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "Café""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["destination"], "Café");
    assert_eq!(json["created_destination"], true);

    // #3: Trailing hierarchy delimiter stripped by server per RFC 3501 §6.3.3.
    let mut stripped_create = State::new("IMAP4rev1 LITERAL+").mailbox("INBOX", &[Some(1)], &[]);
    stripped_create.strip_trailing_delimiter = true;
    let (output, state) = run(
        stripped_create,
        &["folder", "create", "Projects/", "--json"],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Projects/""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "Projects");
    assert_eq!(json["created"], true);

    let mut stripped_existing = State::new("IMAP4rev1 LITERAL+")
        .mailbox("INBOX", &[Some(1)], &[])
        .mailbox("Projects", &[Some(2)], &[]);
    stripped_existing.strip_trailing_delimiter = true;
    let (output, state) = run(
        stripped_existing,
        &["folder", "create", "Projects/", "--if-not-exists", "--json"],
    );
    assert_success(&output);
    assert!(creates(&state.commands).is_empty());
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "Projects");
    assert_eq!(json["created"], false);

    let mut stripped_move =
        State::new("IMAP4rev1 MOVE LITERAL+").mailbox("INBOX", &[Some(10)], &[message(1, "First")]);
    stripped_move.strip_trailing_delimiter = true;
    let (output, state) = run(
        stripped_move,
        &[
            "move",
            "--dest",
            "Projects/",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "Projects/""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "Projects""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["destination"], "Projects");
    assert_eq!(json["created_destination"], true);

    // #4: Under UTF8=ACCEPT, literal `R&-D` does not collide with requesting `R&D`.
    let utf8_amp_create = State::new("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+")
        .mailbox("INBOX", &[Some(1)], &[])
        .mailbox("R&-D", &[Some(2)], &[]);
    let (output, state) = run(utf8_amp_create, &["folder", "create", "R&D", "--json"]);
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "R&D""#]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["folder"], "R&D");
    assert_eq!(json["created"], true);

    let utf8_amp_move = State::new("IMAP4rev1 MOVE ENABLE UTF8=ACCEPT LITERAL+")
        .mailbox("INBOX", &[Some(10)], &[message(1, "First")])
        .mailbox("R&-D", &[Some(20)], &[]);
    let (output, state) = run(
        utf8_amp_move,
        &[
            "move",
            "--dest",
            "R&D",
            "--create-dest",
            "--subject",
            "First",
            "--yes",
            "--json",
        ],
    );
    assert_success(&output);
    assert_eq!(creates(&state.commands), [r#"CREATE "R&D""#]);
    assert_eq!(mutations(&state.commands), [r#"UID MOVE 1 "R&D""#]);
    assert!(state.uids("R&-D").is_empty());
    assert_eq!(state.uids("R&D"), [1]);
    let json: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(json["destination"], "R&D");
    assert_eq!(json["created_destination"], true);

    // #6: Existing \Noselect container fails even with --if-not-exists and --dry-run.
    for args in [
        vec!["folder", "create", "Container", "--json"],
        vec!["folder", "create", "Container", "--if-not-exists", "--json"],
        vec![
            "folder",
            "create",
            "Container",
            "--if-not-exists",
            "--dry-run",
            "--json",
        ],
    ] {
        let noselect_state = State::new("IMAP4rev1 LITERAL+")
            .mailbox("INBOX", &[Some(1)], &[])
            .special("Container", "\\Noselect");
        let (output, state) = run(noselect_state, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {}", stdout(&output));
        assert!(
            stderr(&output).contains("non-selectable"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(creates(&state.commands).is_empty(), "{args:?}");
    }
}
