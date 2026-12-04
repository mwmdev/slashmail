// Upstream `imap::Error` embeds `native_tls::HandshakeError`, which exceeds
// Clippy's `result_large_err` threshold on Windows SChannel.
#![allow(clippy::result_large_err)]

use crate::draft::{AppendAttempt, DraftMailboxSession, HeaderFetch, MailboxListing};
use crate::search;
use anyhow::{Context, Result};
use imap::Session;
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type PlainSession = Session<TcpStream>;
pub type TlsSession = Session<native_tls::TlsStream<TcpStream>>;

const IMAP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IMAP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const LITERAL_MINUS_MAX: usize = 4096;

struct TransportState<S> {
    stream: S,
    read_buf: Vec<u8>,
    read_pos: usize,
    recording_tag: bool,
    recorded_tag: Vec<u8>,
}

impl<S: Read> TransportState<S> {
    fn fill_if_empty(&mut self) -> io::Result<()> {
        if self.read_pos < self.read_buf.len() {
            return Ok(());
        }
        self.read_buf.clear();
        self.read_pos = 0;
        let mut chunk = [0_u8; 8192];
        let n = self.stream.read(&mut chunk)?;
        self.read_buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    fn read_line(&mut self, into: &mut Vec<u8>) -> io::Result<usize> {
        let mut total = 0;
        loop {
            self.fill_if_empty()?;
            if self.read_pos >= self.read_buf.len() {
                return Ok(total);
            }
            let available = &self.read_buf[self.read_pos..];
            if let Some(nl) = available.iter().position(|&b| b == b'\n') {
                let take = nl + 1;
                into.extend_from_slice(&available[..take]);
                self.read_pos += take;
                total += take;
                if self.read_pos >= self.read_buf.len() {
                    self.read_buf.clear();
                    self.read_pos = 0;
                }
                return Ok(total);
            }
            into.extend_from_slice(available);
            total += available.len();
            self.read_buf.clear();
            self.read_pos = 0;
        }
    }
}

/// Shared buffered stream wrapper that returns at most one LF-terminated line
/// per `Read::read` call so `imap::Session`'s internal `BufStream` never
/// buffers past a response line boundary, letting `ImapSession` run raw
/// continuation exchanges (like `APPEND`) on the same connection in sync.
struct SharedTransport<S> {
    state: Arc<Mutex<TransportState<S>>>,
}

impl<S> Clone for SharedTransport<S> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<S> SharedTransport<S> {
    fn new(stream: S) -> Self {
        Self {
            state: Arc::new(Mutex::new(TransportState {
                stream,
                read_buf: Vec::new(),
                read_pos: 0,
                recording_tag: false,
                recorded_tag: Vec::new(),
            })),
        }
    }

    fn begin_tag_capture(&self) {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.recorded_tag.clear();
        state.recording_tag = true;
    }

    fn take_captured_tag(&self) -> String {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.recording_tag = false;
        let bytes = std::mem::take(&mut state.recorded_tag);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl<S: Read> SharedTransport<S> {
    fn read_line(&self, into: &mut Vec<u8>) -> io::Result<usize> {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.read_line(into)
    }
}

impl<S: Write> SharedTransport<S> {
    fn write_all_and_flush(&self, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.stream.write_all(bytes)?;
        state.stream.write_all(b"\r\n")?;
        state.stream.flush()
    }
}

impl<S: Read> Read for SharedTransport<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.fill_if_empty()?;
        if state.read_pos >= state.read_buf.len() {
            return Ok(0);
        }
        let available = &state.read_buf[state.read_pos..];
        let limit = match available.iter().position(|&b| b == b'\n') {
            Some(nl) => (nl + 1).min(buf.len()),
            None => available.len().min(buf.len()),
        };
        buf[..limit].copy_from_slice(&available[..limit]);
        state.read_pos += limit;
        if state.read_pos >= state.read_buf.len() {
            state.read_buf.clear();
            state.read_pos = 0;
        }
        Ok(limit)
    }
}

impl<S: Write> Write for SharedTransport<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        if state.recording_tag {
            for &byte in buf {
                if byte == b' ' || byte == b'\r' || byte == b'\n' {
                    state.recording_tag = false;
                    break;
                }
                state.recorded_tag.push(byte);
            }
        }
        state.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.stream.flush()
    }
}

type SharedPlainSession = Session<SharedTransport<TcpStream>>;
type SharedTlsSession = Session<SharedTransport<native_tls::TlsStream<TcpStream>>>;

enum Inner {
    Plain(SharedPlainSession, SharedTransport<TcpStream>),
    Tls(
        SharedTlsSession,
        SharedTransport<native_tls::TlsStream<TcpStream>>,
    ),
}

pub struct ImapSession {
    inner: Inner,
    capabilities: HashSet<String>,
    /// Whether `ENABLE UTF8=ACCEPT` succeeded after login (RFC 6855).
    utf8_enabled: bool,
    /// The server greeted as Proton Mail Bridge, whose `Labels/...` folders
    /// and `Starred` are views of messages that also sit in exactly one
    /// regular folder.
    proton_bridge: bool,
}

impl ImapSession {
    /// List every mailbox (`LIST "" *`). Quoted names are unescaped; names
    /// sent as literals are kept byte-for-byte.
    pub fn list_all(&mut self) -> Result<Vec<MailboxListing>> {
        let data = self.run_command_and_read_response(r#"LIST "" *"#)?;
        parse_list_response(&data)
    }

    fn can_send_non_sync_literal(&self, len: usize) -> bool {
        self.has_capability("LITERAL+")
            || (self.has_capability("LITERAL-") && len <= LITERAL_MINUS_MAX)
    }

    fn format_mailbox_arg(&self, mailbox: &str) -> Result<String> {
        search::validate_folder_name(mailbox)?;
        if !mailbox.is_ascii()
            && !self.utf8_enabled
            && self.can_send_non_sync_literal(mailbox.len())
        {
            Ok(format!("{{{}+}}\r\n{mailbox}", mailbox.len()))
        } else {
            Ok(format!("\"{}\"", escape_mailbox_name(mailbox)?))
        }
    }

    fn use_mailbox_literal(&self, mailbox: &str) -> bool {
        !mailbox.is_ascii() && !self.utf8_enabled && self.can_send_non_sync_literal(mailbox.len())
    }

    pub fn create(&mut self, mailbox: &str) -> imap::error::Result<()> {
        validate_mailbox_arg(mailbox)?;
        if self.use_mailbox_literal(mailbox) {
            let cmd = format!("CREATE {{{}+}}\r\n{mailbox}", mailbox.len());
            return self.run_command_and_read_response(&cmd).map(|_| ());
        }
        match &mut self.inner {
            Inner::Plain(s, _) => s.create(mailbox),
            Inner::Tls(s, _) => s.create(mailbox),
        }
    }

    pub fn select(&mut self, mailbox: &str) -> imap::error::Result<imap::types::Mailbox> {
        validate_mailbox_arg(mailbox)?;
        if self.use_mailbox_literal(mailbox) {
            let cmd = format!("SELECT {{{}+}}\r\n{mailbox}", mailbox.len());
            let (data, _) = match &mut self.inner {
                Inner::Plain(s, _) => s.run(&cmd),
                Inner::Tls(s, _) => s.run(&cmd),
            }?;
            return parse_mailbox_response(&data);
        }
        match &mut self.inner {
            Inner::Plain(s, _) => s.select(mailbox),
            Inner::Tls(s, _) => s.select(mailbox),
        }
    }

    pub fn examine(&mut self, mailbox: &str) -> imap::error::Result<imap::types::Mailbox> {
        validate_mailbox_arg(mailbox)?;
        if self.use_mailbox_literal(mailbox) {
            let cmd = format!("EXAMINE {{{}+}}\r\n{mailbox}", mailbox.len());
            let (data, _) = match &mut self.inner {
                Inner::Plain(s, _) => s.run(&cmd),
                Inner::Tls(s, _) => s.run(&cmd),
            }?;
            return parse_mailbox_response(&data);
        }
        match &mut self.inner {
            Inner::Plain(s, _) => s.examine(mailbox),
            Inner::Tls(s, _) => s.examine(mailbox),
        }
    }

    /// Run `UID SEARCH`. Queries containing UTF-8 literals declare
    /// `CHARSET UTF-8` unless RFC 6855 `UTF8=ACCEPT` has been enabled, and
    /// must pass `search::ensure_query_supported`, so no continuation is
    /// needed.
    pub fn uid_search(&mut self, query: &str) -> Result<HashSet<u32>> {
        search::ensure_query_supported(self, query)?;
        let command = if query.is_ascii() || self.utf8_enabled {
            std::borrow::Cow::Borrowed(query)
        } else {
            std::borrow::Cow::Owned(format!("CHARSET UTF-8 {query}"))
        };
        let uids = match &mut self.inner {
            Inner::Plain(s, _) => s.uid_search(command.as_ref()),
            Inner::Tls(s, _) => s.uid_search(command.as_ref()),
        }?;
        Ok(uids)
    }

    pub fn uid_fetch(
        &mut self,
        uid_set: &str,
        query: &str,
    ) -> imap::error::Result<imap::types::Fetches> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.uid_fetch(uid_set, query),
            Inner::Tls(s, _) => s.uid_fetch(uid_set, query),
        }
    }

    pub fn uid_mv(&mut self, uid_set: &str, dest: &str) -> imap::error::Result<()> {
        validate_mailbox_arg(dest)?;
        if self.use_mailbox_literal(dest) {
            let cmd = format!("UID MOVE {uid_set} {{{}+}}\r\n{dest}", dest.len());
            return self.run_command_and_read_response(&cmd).map(|_| ());
        }
        match &mut self.inner {
            Inner::Plain(s, _) => s.uid_mv(uid_set, dest),
            Inner::Tls(s, _) => s.uid_mv(uid_set, dest),
        }
    }

    /// UID COPY with the destination sent as a literal (for non-ASCII names
    /// when LITERAL+/LITERAL- permits) or an escaped quoted string.
    pub fn uid_copy(&mut self, uid_set: &str, dest: &str) -> Result<()> {
        let mailbox = self.format_mailbox_arg(dest)?;
        match &mut self.inner {
            Inner::Plain(s, _) => s.uid_copy(uid_set, &mailbox)?,
            Inner::Tls(s, _) => s.uid_copy(uid_set, &mailbox)?,
        }
        Ok(())
    }

    pub fn uid_store(&mut self, uid_set: &str, query: &str) -> imap::error::Result<()> {
        match &mut self.inner {
            Inner::Plain(s, _) => {
                s.uid_store(uid_set, query)?;
                Ok(())
            }
            Inner::Tls(s, _) => {
                s.uid_store(uid_set, query)?;
                Ok(())
            }
        }
    }

    /// Expunge only the given UIDs (RFC 4315 UID EXPUNGE).
    pub fn uid_expunge(&mut self, uid_set: &str) -> imap::error::Result<()> {
        match &mut self.inner {
            Inner::Plain(s, _) => {
                s.uid_expunge(uid_set)?;
                Ok(())
            }
            Inner::Tls(s, _) => {
                s.uid_expunge(uid_set)?;
                Ok(())
            }
        }
    }

    /// Message, unseen, and recent counts for one mailbox. Counts the server
    /// omits stay `None`.
    pub fn status_counts(&mut self, mailbox: &str) -> Result<MailboxCounts> {
        let arg = self.format_mailbox_arg(mailbox)?;
        let command = format!("STATUS {arg} (MESSAGES UNSEEN RECENT)");
        let data = self.run_command_and_read_response(&command)?;
        parse_status_response(&data)
    }

    /// Gmail's `X-GM-MSGID` for each UID of `uid_set` in the selected
    /// mailbox. Gmail lists a message once per label, and the ID is the same
    /// in every label folder. UIDs the server omits are absent.
    pub fn gmail_message_ids(&mut self, uid_set: &str) -> Result<HashMap<u32, u64>> {
        let data =
            self.run_command_and_read_response(&format!("UID FETCH {uid_set} (UID X-GM-MSGID)"))?;
        let mut ids = HashMap::new();
        parse_responses(&data, |_, response| {
            if let imap_proto::Response::Fetch(_, attributes) = response {
                let mut uid = None;
                let mut id = None;
                for attribute in attributes {
                    match attribute {
                        imap_proto::AttributeValue::Uid(value) => uid = Some(value),
                        imap_proto::AttributeValue::GmailMsgId(value) => id = Some(value),
                        _ => {}
                    }
                }
                if let (Some(uid), Some(id)) = (uid, id) {
                    ids.insert(uid, id);
                }
            }
            true
        })?;
        Ok(ids)
    }

    pub fn is_proton_bridge(&self) -> bool {
        self.proton_bridge
    }

    pub fn get_quota_root(
        &mut self,
        mailbox: &str,
    ) -> imap::error::Result<imap::types::QuotaRootResponse> {
        validate_mailbox_arg(mailbox)?;
        match &mut self.inner {
            Inner::Plain(s, _) => s.get_quota_root(mailbox),
            Inner::Tls(s, _) => s.get_quota_root(mailbox),
        }
    }

    pub fn logout(&mut self) -> imap::error::Result<()> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.logout(),
            Inner::Tls(s, _) => s.logout(),
        }
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.contains(&cap.to_uppercase())
    }

    pub fn run_command_and_read_response(&mut self, command: &str) -> imap::error::Result<Vec<u8>> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.run_command_and_read_response(command),
            Inner::Tls(s, _) => s.run_command_and_read_response(command),
        }
    }

    /// Fail unless the server can move messages without touching unrelated
    /// `\Deleted` messages: MOVE, or UIDPLUS for a UID-scoped fallback.
    pub fn ensure_safe_move_supported(&self) -> anyhow::Result<()> {
        if self.has_capability("MOVE") || self.has_capability("UIDPLUS") {
            return Ok(());
        }
        anyhow::bail!("Safe move requires server support for MOVE or UIDPLUS")
    }

    /// Move UIDs to dest. Without MOVE, falls back to UID COPY, STORE
    /// `\Deleted`, and UID EXPUNGE of exactly the same UID set. The fallback is
    /// not atomic: a failure is reported with its phase and never retried.
    pub fn uid_move_or_fallback(&mut self, uid_set: &str, dest: &str) -> anyhow::Result<()> {
        self.ensure_safe_move_supported()?;
        if self.has_capability("MOVE") {
            self.uid_mv(uid_set, dest).context("UID MOVE failed")?;
        } else {
            self.uid_copy(uid_set, dest).context("UID COPY failed")?;
            self.uid_store(uid_set, "+FLAGS (\\Deleted)")
                .context("UID STORE +FLAGS (\\Deleted) failed after COPY")?;
            self.uid_expunge(uid_set)
                .context("UID EXPUNGE failed after COPY and STORE")?;
        }
        Ok(())
    }
}

fn append_over_transport<S: Read + Write>(
    session: &mut Session<SharedTransport<S>>,
    transport: &SharedTransport<S>,
    mailbox_arg: &str,
    bytes: &[u8],
) -> AppendAttempt {
    let command = format!("APPEND {mailbox_arg} (\\Draft) {{{}}}", bytes.len());
    transport.begin_tag_capture();
    if session.run_command(&command).is_err() {
        let _ = transport.take_captured_tag();
        return AppendAttempt::Indeterminate;
    }
    let tag = transport.take_captured_tag();
    if tag.is_empty() {
        return AppendAttempt::Indeterminate;
    }

    // Drain any unilateral untagged responses until `+` continuation, tagged
    // `NO`/`BAD`, `* BYE`, or I/O failure.
    let mut pre_buf = Vec::new();
    loop {
        if pre_buf.is_empty() {
            match transport.read_line(&mut pre_buf) {
                Ok(0) | Err(_) => return AppendAttempt::Indeterminate,
                Ok(_) => {}
            }
        }
        match imap_proto::parser::parse_response(&pre_buf) {
            Ok((_, imap_proto::Response::Continue { .. })) => break,
            Ok((
                _,
                imap_proto::Response::Done {
                    tag: resp_tag,
                    status,
                    ..
                },
            )) if resp_tag.as_bytes() == tag.as_bytes() => {
                return match status {
                    imap_proto::Status::No | imap_proto::Status::Bad | imap_proto::Status::Ok => {
                        AppendAttempt::PreLiteralFailure
                    }
                    _ => AppendAttempt::Indeterminate,
                };
            }
            Ok((
                _,
                imap_proto::Response::Data {
                    status: imap_proto::Status::Bye,
                    ..
                },
            )) => return AppendAttempt::Indeterminate,
            Ok((rest, _)) => {
                pre_buf = rest.to_vec();
            }
            Err(err) if is_nom_incomplete(&err) => match transport.read_line(&mut pre_buf) {
                Ok(0) | Err(_) => return AppendAttempt::Indeterminate,
                Ok(_) => {}
            },
            Err(_) => {
                if pre_buf.starts_with(b"+") {
                    break;
                }
                return AppendAttempt::Indeterminate;
            }
        }
    }

    if transport.write_all_and_flush(bytes).is_err() {
        return AppendAttempt::Indeterminate;
    }

    let mut post_buf = Vec::new();
    loop {
        if post_buf.is_empty() {
            match transport.read_line(&mut post_buf) {
                Ok(0) | Err(_) => return AppendAttempt::Indeterminate,
                Ok(_) => {}
            }
        }
        match imap_proto::parser::parse_response(&post_buf) {
            Ok((
                _,
                imap_proto::Response::Done {
                    tag: resp_tag,
                    status,
                    code,
                    ..
                },
            )) if resp_tag.as_bytes() == tag.as_bytes() => {
                return match status {
                    imap_proto::Status::Ok => {
                        let uids = match code {
                            Some(imap_proto::ResponseCode::AppendUid(_, uids)) => Some(uids),
                            _ => None,
                        };
                        match single_append_uid(uids.as_deref()) {
                            Ok(uid) => AppendAttempt::Saved { uid },
                            Err(()) => AppendAttempt::SavedWithInvalidUidSet,
                        }
                    }
                    imap_proto::Status::No | imap_proto::Status::Bad => AppendAttempt::Rejected,
                    _ => AppendAttempt::Indeterminate,
                };
            }
            Ok((
                _,
                imap_proto::Response::Data {
                    status: imap_proto::Status::Bye,
                    ..
                },
            )) => return AppendAttempt::Indeterminate,
            Ok((rest, _)) => {
                post_buf = rest.to_vec();
            }
            Err(err) if is_nom_incomplete(&err) => match transport.read_line(&mut post_buf) {
                Ok(0) | Err(_) => return AppendAttempt::Indeterminate,
                Ok(_) => {}
            },
            Err(_) => return AppendAttempt::Indeterminate,
        }
    }
}

fn is_nom_incomplete(err: &impl std::fmt::Debug) -> bool {
    format!("{err:?}").starts_with("Incomplete(")
}

fn parse_mailbox_response(data: &[u8]) -> imap::error::Result<imap::types::Mailbox> {
    let mut mailbox = imap::types::Mailbox::default();
    let mut rest = data;
    while !rest.is_empty() {
        let (remaining, response) = imap_proto::parser::parse_response(rest).map_err(|_| {
            imap::error::Error::Io(io::Error::new(
                ErrorKind::InvalidData,
                "invalid mailbox response",
            ))
        })?;
        match response {
            imap_proto::Response::Done {
                code: Some(imap_proto::ResponseCode::ReadOnly),
                ..
            } => {
                mailbox.is_read_only = true;
            }
            imap_proto::Response::Data { code, .. } => match code {
                Some(imap_proto::ResponseCode::HighestModSeq(seq)) => {
                    mailbox.highest_mod_seq = Some(seq);
                }
                Some(imap_proto::ResponseCode::UidValidity(uid)) => {
                    mailbox.uid_validity = Some(uid);
                }
                Some(imap_proto::ResponseCode::UidNext(unext)) => {
                    mailbox.uid_next = Some(unext);
                }
                Some(imap_proto::ResponseCode::Unseen(n)) => {
                    mailbox.unseen = Some(n);
                }
                Some(imap_proto::ResponseCode::PermanentFlags(flags)) => {
                    mailbox
                        .permanent_flags
                        .extend(imap::types::Flag::from_strs(flags));
                }
                _ => {}
            },
            imap_proto::Response::MailboxData(datum) => match datum {
                imap_proto::MailboxDatum::Exists(e) => mailbox.exists = e,
                imap_proto::MailboxDatum::Recent(r) => mailbox.recent = r,
                imap_proto::MailboxDatum::Flags(flags) => {
                    mailbox.flags.extend(imap::types::Flag::from_strs(flags));
                }
                _ => {}
            },
            _ => {}
        }
        rest = remaining;
    }
    Ok(mailbox)
}

impl DraftMailboxSession for ImapSession {
    fn list_mailboxes(&mut self) -> Result<Vec<MailboxListing>> {
        self.list_all()
            .map_err(|_| anyhow::anyhow!("Failed to enumerate mailboxes"))
    }

    fn append_draft(&mut self, folder: &str, bytes: &[u8]) -> AppendAttempt {
        let mailbox_arg = match self.format_mailbox_arg(folder) {
            Ok(arg) => arg,
            Err(_) => return AppendAttempt::PreLiteralFailure,
        };
        match &mut self.inner {
            Inner::Plain(session, transport) => {
                append_over_transport(session, transport, &mailbox_arg, bytes)
            }
            Inner::Tls(session, transport) => {
                append_over_transport(session, transport, &mailbox_arg, bytes)
            }
        }
    }

    fn select_mailbox(&mut self, folder: &str) -> Result<()> {
        self.examine(folder)
            .map(|_| ())
            .map_err(|_| anyhow::anyhow!("Failed to examine the Drafts destination"))
    }

    fn search_message_id(&mut self, message_id: &str) -> Result<Vec<u32>> {
        let query = format!("HEADER Message-ID {}", search::imap_quote(message_id));
        let mut uids = self
            .uid_search(&query)
            .map_err(|_| anyhow::anyhow!("Failed to search for the saved draft identity"))?
            .into_iter()
            .collect::<Vec<_>>();
        uids.sort_unstable();
        Ok(uids)
    }

    fn fetch_message_id_header(&mut self, uid: u32) -> Result<Vec<HeaderFetch>> {
        let fetches = self
            .uid_fetch(&uid.to_string(), "BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)]")
            .map_err(|_| anyhow::anyhow!("Failed to verify a saved draft identity"))?;
        Ok(fetches
            .iter()
            .map(|fetch| HeaderFetch {
                uid: fetch.uid,
                header: fetch.header().map(<[u8]>::to_vec),
            })
            .collect())
    }
}

fn name_attribute_text(attribute: &imap_proto::NameAttribute<'_>) -> String {
    match attribute {
        imap_proto::NameAttribute::NoInferiors => "\\Noinferiors".to_string(),
        imap_proto::NameAttribute::NoSelect => "\\Noselect".to_string(),
        imap_proto::NameAttribute::Marked => "\\Marked".to_string(),
        imap_proto::NameAttribute::Unmarked => "\\Unmarked".to_string(),
        imap_proto::NameAttribute::All => "\\All".to_string(),
        imap_proto::NameAttribute::Archive => "\\Archive".to_string(),
        imap_proto::NameAttribute::Drafts => "\\Drafts".to_string(),
        imap_proto::NameAttribute::Flagged => "\\Flagged".to_string(),
        imap_proto::NameAttribute::Junk => "\\Junk".to_string(),
        imap_proto::NameAttribute::Sent => "\\Sent".to_string(),
        imap_proto::NameAttribute::Trash => "\\Trash".to_string(),
        imap_proto::NameAttribute::Extension(value) => value.to_string(),
        _ => String::new(),
    }
}

fn validate_mailbox_arg(mailbox: &str) -> imap::error::Result<()> {
    search::validate_folder_name(mailbox)
        .map_err(|err| imap::error::Error::Io(io::Error::new(ErrorKind::InvalidInput, err)))
}

/// Escape a mailbox name for the inside of an IMAP quoted string, rejecting
/// control characters rather than altering the name.
fn escape_mailbox_name(mailbox: &str) -> Result<String> {
    let mut escaped = String::with_capacity(mailbox.len());
    for character in mailbox.chars() {
        match character {
            character if character.is_control() => {
                anyhow::bail!("Mailbox name contains a control character");
            }
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            _ => escaped.push(character),
        }
    }
    Ok(escaped)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxCounts {
    pub messages: Option<u32>,
    pub unseen: Option<u32>,
    pub recent: Option<u32>,
}

/// Parse untagged responses one at a time, keeping each response's raw bytes.
fn parse_responses<'a>(
    data: &'a [u8],
    mut visit: impl FnMut(&'a [u8], imap_proto::Response<'a>) -> bool,
) -> Result<()> {
    let mut rest = data;
    while !rest.is_empty() {
        let (remaining, response) = imap_proto::parser::parse_response(rest)
            .map_err(|_| anyhow::anyhow!("Failed to parse the server response"))?;
        if !visit(&rest[..rest.len() - remaining.len()], response) {
            break;
        }
        rest = remaining;
    }
    Ok(())
}

fn parse_list_response(data: &[u8]) -> Result<Vec<MailboxListing>> {
    let mut listed = Vec::new();
    parse_responses(data, |raw, response| {
        if let imap_proto::Response::MailboxData(imap_proto::MailboxDatum::List {
            name_attributes,
            delimiter,
            name,
        }) = response
        {
            listed.push(MailboxListing {
                name: listed_mailbox_name(raw, &name),
                attributes: name_attributes.iter().map(name_attribute_text).collect(),
                // A delimiter is a quoted char or NIL, never a literal.
                delimiter: delimiter.map(|delimiter| unescape_quoted(&delimiter)),
            });
        }
        true
    })?;
    for mailbox in &listed {
        if mailbox.name.chars().any(char::is_control)
            || mailbox
                .delimiter
                .as_deref()
                .is_some_and(|delimiter| delimiter.chars().any(char::is_control))
        {
            anyhow::bail!("Server listed a mailbox containing control characters");
        }
    }
    Ok(listed)
}

/// imap-proto returns a quoted mailbox name with its `\\` and `\"` escapes
/// still in place but a literal name verbatim, without recording which form
/// was used. Decide from the raw response line, which ends with the name.
fn listed_mailbox_name(raw: &[u8], name: &str) -> String {
    let line = raw.strip_suffix(b"\r\n").unwrap_or(raw);
    let is_literal = line
        .strip_suffix(name.as_bytes())
        .and_then(|prefix| prefix.strip_suffix(b"}\r\n"))
        .and_then(|prefix| {
            let open = prefix.iter().rposition(|byte| *byte == b'{')?;
            let digits = std::str::from_utf8(&prefix[open + 1..]).ok()?;
            // Literal lengths may be zero-padded (`{04}`).
            let length: usize = digits.parse().ok()?;
            (digits.bytes().all(|byte| byte.is_ascii_digit()) && length == name.len()).then_some(())
        })
        .is_some();
    if is_literal || !line.ends_with(b"\"") {
        return name.to_string();
    }
    unescape_quoted(name)
}

/// Remove the `\` of each quoted-pair (`\\`, `\"`) that imap-proto leaves in
/// a quoted string.
fn unescape_quoted(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => decoded.extend(characters.next()),
            character => decoded.push(character),
        }
    }
    decoded
}

/// Take the counts from the STATUS response to the single STATUS command
/// just sent (its echoed name is not compared: it may be escaped).
fn parse_status_response(data: &[u8]) -> Result<MailboxCounts> {
    let mut counts = None;
    parse_responses(data, |_, response| {
        if let imap_proto::Response::MailboxData(imap_proto::MailboxDatum::Status {
            status, ..
        }) = response
        {
            let mut found = MailboxCounts::default();
            for attribute in status {
                match attribute {
                    imap_proto::StatusAttribute::Messages(value) => found.messages = Some(value),
                    imap_proto::StatusAttribute::Unseen(value) => found.unseen = Some(value),
                    imap_proto::StatusAttribute::Recent(value) => found.recent = Some(value),
                    _ => {}
                }
            }
            counts = Some(found);
            return false;
        }
        true
    })?;
    counts.ok_or_else(|| anyhow::anyhow!("Server sent no STATUS response"))
}

fn single_append_uid(uids: Option<&[imap_proto::UidSetMember]>) -> Result<Option<u32>, ()> {
    match uids {
        None => Ok(None),
        Some([imap_proto::UidSetMember::Uid(uid)]) if *uid != 0 => Ok(Some(*uid)),
        Some([imap_proto::UidSetMember::UidRange(range)])
            if range.start() == range.end() && *range.start() != 0 =>
        {
            Ok(Some(*range.start()))
        }
        Some(_) => Err(()),
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Refuse plaintext IMAP to any host that is not loopback. Callers invoke
/// this before prompting for passwords or opening sockets.
pub fn ensure_secure_transport(host: &str, tls: bool) -> Result<()> {
    if tls || is_loopback_host(host) {
        return Ok(());
    }
    anyhow::bail!("IMAP connections to non-loopback hosts require TLS")
}

pub fn connect(host: &str, port: u16, tls: bool, user: &str, pass: &str) -> Result<ImapSession> {
    ensure_secure_transport(host, tls)?;

    let (mut session, greeting) = if tls {
        let tls_connector = native_tls::TlsConnector::builder()
            .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
            .danger_accept_invalid_certs(false)
            .danger_accept_invalid_hostnames(false)
            .build()
            .context("Failed to create TLS connector")?;
        let tcp = connect_tcp(host, port, IMAP_CONNECT_TIMEOUT, IMAP_IO_TIMEOUT, false)
            .with_context(|| format!("Failed to connect to {host}:{port}"))?;
        let tls = tls_connector
            .connect(host, tcp)
            .with_context(|| format!("Failed to TLS-connect to {host}:{port}"))?;
        let transport = SharedTransport::new(tls);
        let mut client = imap::Client::new(transport.clone());
        let greeting = client
            .read_greeting()
            .context("Failed to read the IMAP greeting")?;
        let s = client
            .login(user, pass)
            .map_err(|e| e.0)
            .context("IMAP login failed")?;
        (Inner::Tls(s, transport), greeting)
    } else {
        let tcp = connect_tcp(host, port, IMAP_CONNECT_TIMEOUT, IMAP_IO_TIMEOUT, true)
            .with_context(|| format!("Failed to connect to {host}:{port}"))?;
        let transport = SharedTransport::new(tcp);
        let mut client = imap::Client::new(transport.clone());
        let greeting = client
            .read_greeting()
            .context("Failed to read the IMAP greeting")?;
        let s = client
            .login(user, pass)
            .map_err(|e| e.0)
            .context("IMAP login failed")?;
        (Inner::Plain(s, transport), greeting)
    };

    let caps = match &mut session {
        Inner::Plain(s, _) => s.capabilities(),
        Inner::Tls(s, _) => s.capabilities(),
    }
    .context("Failed to fetch capabilities")?;
    let capabilities: HashSet<String> = [
        "SORT",
        "MOVE",
        "QUOTA",
        "UIDPLUS",
        "LITERAL+",
        "LITERAL-",
        "X-GM-EXT-1",
        "UTF8=ACCEPT",
        "ENABLE",
    ]
    .iter()
    .filter(|c| caps.has_str(**c))
    .map(|c| c.to_string())
    .collect();
    drop(caps);

    let mut utf8_enabled = false;
    if capabilities.contains("ENABLE") && capabilities.contains("UTF8=ACCEPT") {
        let enable_result = match &mut session {
            Inner::Plain(s, _) => s.run_command_and_read_response("ENABLE UTF8=ACCEPT"),
            Inner::Tls(s, _) => s.run_command_and_read_response("ENABLE UTF8=ACCEPT"),
        };
        match enable_result {
            Ok(data) => {
                utf8_enabled = parse_enabled_utf8(&data)?;
            }
            Err(imap::error::Error::No(_) | imap::error::Error::Bad(_)) => {}
            Err(error) => return Err(error).context("Failed to enable UTF8=ACCEPT"),
        }
    }

    Ok(ImapSession {
        inner: session,
        capabilities,
        utf8_enabled,
        proton_bridge: is_proton_bridge_greeting(&greeting),
    })
}

fn parse_enabled_utf8(data: &[u8]) -> Result<bool> {
    let mut enabled = false;
    parse_responses(data, |raw, response| {
        if let imap_proto::Response::Capabilities(caps) = response {
            let is_enabled_line = raw
                .strip_prefix(b"* ")
                .map(|rest| {
                    let trimmed = rest.trim_ascii_start();
                    trimmed.len() >= b"ENABLED".len()
                        && trimmed[..b"ENABLED".len()].eq_ignore_ascii_case(b"ENABLED")
                        && trimmed
                            .get(b"ENABLED".len())
                            .is_none_or(|b| b.is_ascii_whitespace())
                })
                .unwrap_or(false);
            if is_enabled_line
                && caps.iter().any(|cap| match cap {
                    imap_proto::Capability::Atom(name) => name.eq_ignore_ascii_case("UTF8=ACCEPT"),
                    _ => false,
                })
            {
                enabled = true;
                return false;
            }
        }
        true
    })?;
    Ok(enabled)
}

/// Proton Mail Bridge greets with `* OK [...] ProtonMailBridge 03.23.01 -
/// gluon session ID 1`.
fn is_proton_bridge_greeting(greeting: &[u8]) -> bool {
    greeting
        .windows(b"ProtonMailBridge".len())
        .any(|window| window == b"ProtonMailBridge")
}

fn connect_tcp(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    io_timeout: Duration,
    require_loopback: bool,
) -> io::Result<TcpStream> {
    let addresses = (host, port).to_socket_addrs()?;
    let started = Instant::now();
    let mut last_error = None;

    for address in addresses {
        if require_loopback && !address.ip().is_loopback() {
            last_error = Some(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing plaintext connection to non-loopback address {}",
                    address.ip()
                ),
            ));
            continue;
        }
        let remaining = connect_timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }

        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => {
                stream.set_read_timeout(Some(io_timeout))?;
                stream.set_write_timeout(Some(io_timeout))?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::TimedOut,
            format!("could not connect within {connect_timeout:?}"),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn command_tag(command: &str) -> &str {
        command.split_whitespace().next().unwrap()
    }

    fn read_command(reader: &mut BufReader<TcpStream>) -> String {
        let mut command = String::new();
        reader.read_line(&mut command).unwrap();
        command
    }

    fn literal_length(command: &str) -> usize {
        command
            .rsplit_once('{')
            .unwrap()
            .1
            .trim_end()
            .trim_end_matches('}')
            .parse()
            .unwrap()
    }

    fn scripted_session<F>(append_handler: F) -> (ImapSession, thread::JoinHandle<()>)
    where
        F: FnOnce(&mut BufReader<TcpStream>, &mut TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            stream.write_all(b"* OK scripted IMAP server\r\n").unwrap();

            let login = read_command(&mut reader);
            assert!(login.contains(" LOGIN "));
            writeln!(stream, "{} OK logged in\r", command_tag(&login)).unwrap();

            let capability = read_command(&mut reader);
            assert!(capability.contains(" CAPABILITY"));
            write!(
                stream,
                "* CAPABILITY IMAP4rev1 UIDPLUS\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();

            append_handler(&mut reader, &mut stream);
        });

        let session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        (session, server)
    }

    #[test]
    fn is_loopback_ipv4() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.42.0.9"));
    }

    #[test]
    fn is_loopback_ipv6() {
        assert!(is_loopback_host("::1"));
    }

    #[test]
    fn is_loopback_localhost() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
    }

    #[test]
    fn is_loopback_remote_host() {
        assert!(!is_loopback_host("example.com"));
    }

    #[test]
    fn append_mailbox_is_escaped_for_the_upstream_builder() {
        assert_eq!(
            escape_mailbox_name("Drafts \"2026\"\\saved").unwrap(),
            "Drafts \\\"2026\\\"\\\\saved"
        );
    }

    #[test]
    fn append_mailbox_rejects_controls() {
        for mailbox in ["Drafts\nInjected", "Drafts\rInjected", "Drafts\0Injected"] {
            assert!(escape_mailbox_name(mailbox).is_err());
        }
    }

    #[test]
    fn appenduid_requires_exactly_one_uid() {
        use imap_proto::UidSetMember::{Uid, UidRange};

        assert_eq!(single_append_uid(None), Ok(None));
        assert_eq!(single_append_uid(Some(&[Uid(42)])), Ok(Some(42)));
        assert_eq!(single_append_uid(Some(&[UidRange(42..=42)])), Ok(Some(42)));
        assert_eq!(single_append_uid(Some(&[Uid(0)])), Err(()));
        assert_eq!(single_append_uid(Some(&[UidRange(0..=0)])), Err(()));
        assert_eq!(single_append_uid(Some(&[UidRange(42..=43)])), Err(()));
        assert_eq!(single_append_uid(Some(&[Uid(42), Uid(43)])), Err(()));
    }

    #[test]
    fn append_rejection_before_literal_is_a_definite_failure() {
        let (mut session, server) = scripted_session(|reader, stream| {
            let append = read_command(reader);
            assert!(append.contains(" APPEND "));
            writeln!(stream, "{} NO rejected\r", command_tag(&append)).unwrap();
        });

        assert_eq!(
            session.append_draft("Drafts", b"body"),
            AppendAttempt::PreLiteralFailure
        );
        server.join().unwrap();
    }

    #[test]
    fn append_disconnect_after_literal_is_indeterminate() {
        let (mut session, server) = scripted_session(|reader, stream| {
            let append = read_command(reader);
            let length = literal_length(&append);
            stream.write_all(b"+ continue\r\n").unwrap();
            let mut literal = vec![0; length + 2];
            reader.read_exact(&mut literal).unwrap();
            assert_eq!(&literal[length..], b"\r\n");
        });

        assert_eq!(
            session.append_draft("Drafts", b"body"),
            AppendAttempt::Indeterminate
        );
        server.join().unwrap();
    }

    #[test]
    fn append_escapes_mailbox_on_the_wire_and_accepts_one_uid() {
        let (mut session, server) = scripted_session(|reader, stream| {
            let append = read_command(reader);
            assert!(append.contains(r#" APPEND "Drafts \"2026\"\\saved" (\Draft) {4}"#));
            let length = literal_length(&append);
            stream.write_all(b"+ continue\r\n").unwrap();
            let mut literal = vec![0; length + 2];
            reader.read_exact(&mut literal).unwrap();
            assert_eq!(&literal, b"body\r\n");
            writeln!(
                stream,
                "{} OK [APPENDUID 1 42] appended\r",
                command_tag(&append)
            )
            .unwrap();
        });

        assert_eq!(
            session.append_draft("Drafts \"2026\"\\saved", b"body"),
            AppendAttempt::Saved { uid: Some(42) }
        );
        server.join().unwrap();
    }

    #[test]
    fn special_use_attributes_keep_drafts_discovery_working() {
        assert_eq!(
            name_attribute_text(&imap_proto::NameAttribute::Drafts),
            "\\Drafts"
        );
        assert_eq!(
            name_attribute_text(&imap_proto::NameAttribute::NoSelect),
            "\\Noselect"
        );
    }

    #[test]
    fn is_loopback_private_ip() {
        assert!(!is_loopback_host("192.168.1.1"));
    }

    #[test]
    fn listed_names_decode_quoted_escapes_but_keep_literals_verbatim() {
        let response = b"* LIST (\\HasNoChildren) \"/\" \"Quote \\\"Q\\\" \\\\ back\"\r\n\
* LIST () \"/\" {10}\r\nWork\\Plans\r\n\
* LIST () \"/\" {5}\r\nEnds\"\r\n\
* LIST () \"/\" {007}\r\nA\\B \\\"\"\r\n\
* LIST (\\All) \"/\" Everything\r\n\
* LIST () \"/\" inbox\r\n";
        let listed = parse_list_response(response).unwrap();
        let names: Vec<&str> = listed.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            [
                r#"Quote "Q" \ back"#,
                r"Work\Plans",
                "Ends\"",
                "A\\B \\\"\"",
                "Everything",
                "INBOX"
            ]
        );
        assert_eq!(listed[4].attributes, ["\\All"]);
    }

    #[test]
    fn status_counts_ignore_the_echoed_name_and_keep_missing_counts_unknown() {
        let escaped = b"* STATUS \"A\\\"B\" (MESSAGES 5 UNSEEN 1 RECENT 0)\r\n";
        assert_eq!(
            parse_status_response(escaped).unwrap(),
            MailboxCounts {
                messages: Some(5),
                unseen: Some(1),
                recent: Some(0)
            }
        );
        let partial = b"* STATUS \"Projects (2024)\" (UNSEEN 2)\r\n";
        assert_eq!(
            parse_status_response(partial).unwrap(),
            MailboxCounts {
                messages: None,
                unseen: Some(2),
                recent: None
            }
        );
        assert!(parse_status_response(b"* STATUS \"B\" (MESSAGES x)\r\n").is_err());
        assert!(parse_status_response(b"").is_err());
    }

    #[test]
    fn plaintext_is_refused_for_remote_hosts_before_resolution() {
        for host in ["mail.example.invalid", "192.168.1.1", "10.0.0.1"] {
            let error = connect(host, 143, false, "user", "password")
                .err()
                .unwrap()
                .to_string();
            assert_eq!(error, "IMAP connections to non-loopback hosts require TLS");
        }
        for host in ["localhost", "127.0.0.1", "::1"] {
            assert!(ensure_secure_transport(host, false).is_ok());
        }
        assert!(ensure_secure_transport("mail.example.invalid", true).is_ok());
    }

    #[test]
    fn configured_tcp_stream_has_read_and_write_deadlines() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let accepting = thread::spawn(move || listener.accept().unwrap());
        let io_timeout = Duration::from_millis(1_234);

        let stream = connect_tcp(
            "127.0.0.1",
            address.port(),
            Duration::from_secs(1),
            io_timeout,
            true,
        )
        .unwrap();

        assert_eq!(stream.read_timeout().unwrap(), Some(io_timeout));
        assert_eq!(stream.write_timeout().unwrap(), Some(io_timeout));
        drop(stream);
        accepting.join().unwrap();
    }

    #[test]
    fn connect_tcp_rejects_non_loopback_when_required() {
        let err = connect_tcp(
            "192.0.2.1",
            1143,
            Duration::from_secs(1),
            Duration::from_secs(1),
            true,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("non-loopback"));
    }

    #[test]
    fn append_drains_untagged_responses_before_continuation() {
        let (mut session, server) = scripted_session(|reader, stream| {
            let append = read_command(reader);
            assert!(append.contains(" APPEND "));
            stream
                .write_all(b"* 3 EXISTS\r\n* OK still alive\r\n+ ready\r\n")
                .unwrap();
            let length = literal_length(&append);
            let mut literal = vec![0; length + 2];
            reader.read_exact(&mut literal).unwrap();
            assert_eq!(&literal, b"body\r\n");
            writeln!(
                stream,
                "{} OK [APPENDUID 1 77] appended\r",
                command_tag(&append)
            )
            .unwrap();
        });

        assert_eq!(
            session.append_draft("Drafts", b"body"),
            AppendAttempt::Saved { uid: Some(77) }
        );
        server.join().unwrap();
    }

    #[test]
    fn append_bye_before_continuation_is_indeterminate() {
        let (mut session, server) = scripted_session(|reader, stream| {
            let append = read_command(reader);
            assert!(append.contains(" APPEND "));
            stream.write_all(b"* BYE server shutting down\r\n").unwrap();
        });

        assert_eq!(
            session.append_draft("Drafts", b"body"),
            AppendAttempt::Indeterminate
        );
        server.join().unwrap();
    }

    #[test]
    fn parse_list_response_rejects_control_characters() {
        let response = b"* LIST () \"/\" {9}\r\nBad\r\nName\r\n";
        assert!(parse_list_response(response).is_err());
        let nul_response = b"* LIST () \"/\" {8}\r\nBad\x00Name\r\n";
        assert!(parse_list_response(nul_response).is_err());
    }

    #[test]
    fn mailbox_methods_reject_control_characters() {
        let (mut session, server) = scripted_session(|_, _| {});
        for bad in ["", "Bad\0Name", "Bad\nName", "Bad\u{1b}Name"] {
            assert!(session.select(bad).is_err());
            assert!(session.examine(bad).is_err());
            assert!(session.create(bad).is_err());
            assert!(session.uid_mv("1", bad).is_err());
            assert!(session.get_quota_root(bad).is_err());
        }
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn enable_utf8_accept_and_non_ascii_literal_mailbox() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            stream.write_all(b"* OK scripted IMAP server\r\n").unwrap();

            let login = read_command(&mut reader);
            writeln!(stream, "{} OK logged in\r", command_tag(&login)).unwrap();

            let capability = read_command(&mut reader);
            write!(
                stream,
                "* CAPABILITY IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();

            let enable = read_command(&mut reader);
            assert!(enable.contains(" ENABLE UTF8=ACCEPT"));
            write!(
                stream,
                "* ENABLED UTF8=ACCEPT\r\n{} OK enabled\r\n",
                command_tag(&enable)
            )
            .unwrap();

            let examine = read_command(&mut reader);
            assert!(examine.contains(" EXAMINE \"Envoyés\""));
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
        });

        let mut session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        assert!(session.utf8_enabled);
        session.examine("Envoyés").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn non_ascii_mailbox_uses_literal_when_utf8_not_enabled_and_literal_plus_supported() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            stream.write_all(b"* OK scripted IMAP server\r\n").unwrap();
            let login = read_command(&mut reader);
            writeln!(stream, "{} OK logged in\r", command_tag(&login)).unwrap();
            let capability = read_command(&mut reader);
            write!(
                stream,
                "* CAPABILITY IMAP4rev1 LITERAL+\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();

            let examine = read_command(&mut reader);
            assert!(examine.contains(" EXAMINE {8+}\r\n"));
            let name_line = read_command(&mut reader);
            assert_eq!(name_line, "Envoyés\r\n");
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
        });

        let mut session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        assert!(!session.utf8_enabled);
        session.examine("Envoyés").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn parse_enabled_utf8_requires_enabled_response_line() {
        assert!(parse_enabled_utf8(b"* ENABLED UTF8=ACCEPT\r\n").unwrap());
        assert!(parse_enabled_utf8(b"* enabled utf8=accept\r\n").unwrap());
        assert!(
            !parse_enabled_utf8(b"* CAPABILITY IMAP4rev1 UTF8=ACCEPT\r\n* ENABLED\r\n").unwrap()
        );
    }

    #[test]
    fn uid_search_omits_charset_when_utf8_enabled() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            stream.write_all(b"* OK scripted IMAP server\r\n").unwrap();
            let login = read_command(&mut reader);
            writeln!(stream, "{} OK logged in\r", command_tag(&login)).unwrap();
            let capability = read_command(&mut reader);
            write!(
                stream,
                "* CAPABILITY IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();
            let enable = read_command(&mut reader);
            assert!(enable.ends_with(" ENABLE UTF8=ACCEPT\r\n"));
            writeln!(
                stream,
                "* ENABLED UTF8=ACCEPT\r\n{} OK enabled\r",
                command_tag(&enable)
            )
            .unwrap();

            let search = read_command(&mut reader);
            assert!(
                search.contains(" UID SEARCH SUBJECT {5+}\r\n") && !search.contains("CHARSET"),
                "unexpected UID SEARCH command: {search:?}"
            );
            let literal_body = read_command(&mut reader);
            assert_eq!(literal_body, "café\r\n");
            writeln!(
                stream,
                "* SEARCH 7\r\n{} OK searched\r",
                command_tag(&search)
            )
            .unwrap();
        });

        let mut session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        assert!(session.utf8_enabled);
        let uids = session.uid_search("SUBJECT {5+}\r\ncafé").unwrap();
        assert_eq!(uids, HashSet::from([7]));
        server.join().unwrap();
    }
}
