// Upstream `imap::Error` embeds `native_tls::HandshakeError`, which exceeds
// Clippy's `result_large_err` threshold on Windows SChannel.
#![allow(clippy::result_large_err)]

pub use crate::model::MailboxCounts;
use crate::model::{
    imap_quote, validate_folder_name, validate_query_literals, AppendAttempt, FetchedHeader,
    HeaderFetch, ListedMailbox, MailboxListing, MessageFetch, OpenedMailbox, QuotaResource,
    SortOutcome, ValidatedMailbox,
};
use anyhow::{bail, Context, Result};
use imap::types::Flag;
use imap::Session;
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_IO_TIMEOUT_SECS: u64 = 30;
const IMAP_CONNECT_TIMEOUT: Duration = Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS);
const IMAP_IO_TIMEOUT: Duration = Duration::from_secs(DEFAULT_IO_TIMEOUT_SECS);
const LITERAL_MINUS_MAX: usize = 4096;

/// TCP connect and per-operation socket I/O deadlines for an IMAP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImapTimeouts {
    pub connect: Duration,
    pub io: Duration,
}

impl Default for ImapTimeouts {
    fn default() -> Self {
        Self {
            connect: IMAP_CONNECT_TIMEOUT,
            io: IMAP_IO_TIMEOUT,
        }
    }
}

impl ImapTimeouts {
    pub fn uniform(timeout: Duration) -> Self {
        Self {
            connect: timeout,
            io: timeout,
        }
    }

    pub fn from_secs_option(timeout_secs: Option<u64>) -> Self {
        timeout_secs
            .map(Duration::from_secs)
            .map(Self::uniform)
            .unwrap_or_default()
    }
}

/// `(uid, raw_header_bytes)` returned by [`VerifiedReadMailbox::fetch_message_id_headers`].
pub type MessageIdHeader = (u32, Vec<u8>);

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

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let available = &self.read_buf[self.read_pos..];
        let copied = available.len().min(buf.len());
        if copied > 0 {
            buf[..copied].copy_from_slice(&available[..copied]);
            self.read_pos += copied;
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
        }
        if copied < buf.len() {
            self.stream.read_exact(&mut buf[copied..])?;
        }
        Ok(())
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

    fn read_exact(&self, buf: &mut [u8]) -> io::Result<()> {
        let mut state = self.state.lock().expect("transport mutex poisoned");
        state.read_exact(buf)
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

/// An authenticated IMAP session.
///
/// Raw mailbox selection, UID mutation, and arbitrary `FETCH` primitives are
/// private to this module; callers must open a [`VerifiedReadMailbox`] or
/// [`VerifiedWriteMailbox`] so read-only `BODY.PEEK` fetches, server-listed
/// mailbox names, and `UIDVALIDITY` checks are enforced at compile time.
///
/// # Compile-time invariants
///
/// Direct UID mutations on `ImapSession` (without `select_verified`) do not compile:
///
/// ```compile_fail
/// use slashmail::connection::ImapSession;
///
/// fn mutate_without_verification(session: &mut ImapSession) {
///     let _ = session.uid_store("1", "+FLAGS (\\Seen)");
/// }
/// ```
///
/// Raw `BODY[]` fetches on `ImapSession` do not compile:
///
/// ```compile_fail
/// use slashmail::connection::ImapSession;
///
/// fn raw_body_fetch(session: &mut ImapSession) {
///     let _ = session.uid_fetch("1", "BODY[]");
/// }
/// ```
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

/// A mailbox opened read-only via `EXAMINE`.
///
/// Every header/body fetch hardcodes `BODY.PEEK` so read-only operations never
/// set `\Seen`, and unsolicited `FETCH` responses for unrequested UIDs are
/// discarded before returning to callers.
///
/// # Compile-time invariants
///
/// Raw `BODY[]` fetches are not exposed on `VerifiedReadMailbox`:
///
/// ```compile_fail
/// use slashmail::connection::VerifiedReadMailbox;
///
/// fn fetch_marking_seen(mailbox: &mut VerifiedReadMailbox<'_>) {
///     let _ = mailbox.uid_fetch("1", "BODY[]");
/// }
/// ```
pub struct VerifiedReadMailbox<'a> {
    session: &'a mut ImapSession,
    opened: OpenedMailbox,
}

/// A server-listed mailbox opened read-write via `SELECT` after verifying that
/// its `UIDVALIDITY` matches the search-time snapshot.
///
/// # Compile-time invariants
///
/// Passing a raw `&str` destination to `move_uids` fails to compile:
///
/// ```compile_fail
/// use slashmail::connection::VerifiedWriteMailbox;
///
/// fn move_to_raw_str(mailbox: &mut VerifiedWriteMailbox<'_>) {
///     let _ = mailbox.move_uids("1", "Trash");
/// }
/// ```
pub struct VerifiedWriteMailbox<'a> {
    session: &'a mut ImapSession,
}

impl ImapSession {
    /// Whether RFC 6855 `UTF8=ACCEPT` was enabled after login.
    pub fn utf8_enabled(&self) -> bool {
        self.utf8_enabled
    }

    /// List every mailbox (`LIST "" *`). Quoted names (including quoted UTF-8
    /// from `UTF8=ACCEPT` servers) are unescaped; names sent as literals are
    /// kept byte-for-byte.
    pub fn list_all(&mut self) -> Result<Vec<MailboxListing>> {
        let data = match &mut self.inner {
            Inner::Plain(s, transport) => list_over_transport(s, transport)?,
            Inner::Tls(s, transport) => list_over_transport(s, transport)?,
        };
        parse_list_response(&data)
    }

    fn can_send_non_sync_literal(&self, len: usize) -> bool {
        self.has_capability("LITERAL+")
            || (self.has_capability("LITERAL-") && len <= LITERAL_MINUS_MAX)
    }

    fn format_mailbox_arg(&self, mailbox: &str) -> Result<String> {
        validate_folder_name(mailbox)?;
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

    /// EXAMINE a server-listed mailbox read-only (for search / multi-folder count).
    pub fn examine_listed(&mut self, folder: &ListedMailbox) -> Result<VerifiedReadMailbox<'_>> {
        let opened = self.examine(folder.as_str())?;
        Ok(VerifiedReadMailbox {
            session: self,
            opened: OpenedMailbox {
                uid_validity: opened.uid_validity,
                exists: opened.exists,
            },
        })
    }

    /// EXAMINE a server-listed mailbox read-only and require `UIDVALIDITY` to
    /// match the search-time snapshot (for read / export).
    pub fn examine_verified(
        &mut self,
        folder: &ListedMailbox,
        expected_uid_validity: NonZeroU32,
    ) -> Result<VerifiedReadMailbox<'_>> {
        let shown = crate::utf7::display(folder.as_str());
        let opened = self
            .examine(folder.as_str())
            .with_context(|| format!("Failed to examine '{shown}'"))?;
        if opened.uid_validity != Some(expected_uid_validity.get()) {
            bail!("Mailbox UIDVALIDITY changed; search again before acting ('{shown}')");
        }
        Ok(VerifiedReadMailbox {
            session: self,
            opened: OpenedMailbox {
                uid_validity: opened.uid_validity,
                exists: opened.exists,
            },
        })
    }

    /// EXAMINE a validated (possibly server-unlisted) source folder read-only
    /// (for reply / attachments / single-folder count).
    pub fn examine_source(&mut self, folder: &ValidatedMailbox) -> Result<VerifiedReadMailbox<'_>> {
        let opened = self.examine(folder.as_str())?;
        Ok(VerifiedReadMailbox {
            session: self,
            opened: OpenedMailbox {
                uid_validity: opened.uid_validity,
                exists: opened.exists,
            },
        })
    }

    /// SELECT a server-listed mailbox read-write and require `UIDVALIDITY` to
    /// match the search-time snapshot (for delete / move / mark).
    ///
    /// # Compile-time invariants
    ///
    /// Passing a raw `&str` instead of a [`ListedMailbox`] fails to compile:
    ///
    /// ```compile_fail
    /// use std::num::NonZeroU32;
    /// use slashmail::connection::ImapSession;
    ///
    /// fn select_raw_str(session: &mut ImapSession) {
    ///     let uid_validity = NonZeroU32::new(1).unwrap();
    ///     let _ = session.select_verified("INBOX", uid_validity);
    /// }
    /// ```
    ///
    /// Passing a plain `u32` (such as `0`) instead of [`NonZeroU32`] fails to compile:
    ///
    /// ```compile_fail
    /// use slashmail::connection::ImapSession;
    /// use slashmail::model::ListedMailbox;
    ///
    /// fn select_with_zero_u32(session: &mut ImapSession, folder: &ListedMailbox) {
    ///     let _ = session.select_verified(folder, 0_u32);
    /// }
    /// ```
    pub fn select_verified(
        &mut self,
        folder: &ListedMailbox,
        expected_uid_validity: NonZeroU32,
    ) -> Result<VerifiedWriteMailbox<'_>> {
        let shown = crate::utf7::display(folder.as_str());
        let opened = self
            .select(folder.as_str())
            .with_context(|| format!("Failed to select '{shown}'"))?;
        if opened.uid_validity != Some(expected_uid_validity.get()) {
            bail!("Mailbox UIDVALIDITY changed; search again before acting ('{shown}')");
        }
        Ok(VerifiedWriteMailbox { session: self })
    }

    /// Compute the wire mailbox name for IMAP `CREATE`.
    ///
    /// When RFC 6855 `UTF8=ACCEPT` is enabled, returns the validated UTF-8
    /// name verbatim. Otherwise (RFC 3501 §5.1.3), preserves already-canonical
    /// ASCII modified UTF-7 (such as `Caf&AOk-` or `R&-D`) verbatim and
    /// encodes non-ASCII names and unescaped `&` (such as `R&D`) with
    /// [`crate::utf7::encode`].
    pub fn wire_create_name(&self, requested: &str) -> Result<String> {
        validate_folder_name(requested)?;
        if self.utf8_enabled || (requested.is_ascii() && crate::utf7::decode(requested).is_some()) {
            Ok(requested.to_string())
        } else {
            Ok(crate::utf7::encode(requested))
        }
    }

    /// Create a mailbox using the wire name produced by [`Self::wire_create_name`].
    pub fn create_mailbox(&mut self, wire_name: &str) -> Result<()> {
        self.create(wire_name).context("IMAP CREATE failed")
    }

    fn create(&mut self, mailbox: &str) -> imap::error::Result<()> {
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

    fn select(&mut self, mailbox: &str) -> imap::error::Result<imap::types::Mailbox> {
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

    fn examine(&mut self, mailbox: &str) -> imap::error::Result<imap::types::Mailbox> {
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
    /// must pass `validate_query_literals`, so no continuation is
    /// needed.
    fn uid_search(&mut self, query: &str) -> Result<HashSet<u32>> {
        validate_query_literals(
            self.has_capability("LITERAL+"),
            self.has_capability("LITERAL-"),
            query,
        )?;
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

    fn uid_fetch(
        &mut self,
        uid_set: &str,
        query: &str,
    ) -> imap::error::Result<imap::types::Fetches> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.uid_fetch(uid_set, query),
            Inner::Tls(s, _) => s.uid_fetch(uid_set, query),
        }
    }

    fn uid_mv(&mut self, uid_set: &str, dest: &str) -> imap::error::Result<()> {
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
    fn uid_copy(&mut self, uid_set: &str, dest: &str) -> Result<()> {
        let mailbox = self.format_mailbox_arg(dest)?;
        match &mut self.inner {
            Inner::Plain(s, _) => s.uid_copy(uid_set, &mailbox)?,
            Inner::Tls(s, _) => s.uid_copy(uid_set, &mailbox)?,
        }
        Ok(())
    }

    fn uid_store(&mut self, uid_set: &str, query: &str) -> imap::error::Result<()> {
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
    fn uid_expunge(&mut self, uid_set: &str) -> imap::error::Result<()> {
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
    fn gmail_message_ids(&mut self, uid_set: &str) -> Result<HashMap<u32, u64>> {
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

    /// Query IMAP quota resources (`GETQUOTAROOT`) for `mailbox`.
    pub fn quota_resources(&mut self, mailbox: &str) -> Result<Vec<QuotaResource>> {
        validate_folder_name(mailbox)?;
        let response = match &mut self.inner {
            Inner::Plain(s, _) => s.get_quota_root(mailbox),
            Inner::Tls(s, _) => s.get_quota_root(mailbox),
        }
        .context("GETQUOTAROOT failed")?;
        Ok(response
            .quotas()
            .iter()
            .flat_map(|quota| quota.resources.iter())
            .map(|resource| QuotaResource {
                name: resource.name.to_string(),
                used: resource.usage,
                limit: resource.limit,
            })
            .collect())
    }

    pub fn logout(&mut self) -> Result<()> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.logout()?,
            Inner::Tls(s, _) => s.logout()?,
        }
        Ok(())
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.contains(&cap.to_uppercase())
    }

    fn run_command_and_read_response(&mut self, command: &str) -> imap::error::Result<Vec<u8>> {
        match &mut self.inner {
            Inner::Plain(s, _) => s.run_command_and_read_response(command),
            Inner::Tls(s, _) => s.run_command_and_read_response(command),
        }
    }

    /// Fail unless the server can move messages without touching unrelated
    /// `\Deleted` messages: MOVE, or UIDPLUS for a UID-scoped fallback.
    pub fn ensure_safe_move_supported(&self) -> Result<()> {
        if self.has_capability("MOVE") || self.has_capability("UIDPLUS") {
            return Ok(());
        }
        bail!("Safe move requires server support for MOVE or UIDPLUS")
    }

    /// Move UIDs to dest. Without MOVE, falls back to UID COPY, STORE
    /// `\Deleted`, and UID EXPUNGE of exactly the same UID set. The fallback is
    /// not atomic: a failure is reported with its phase and never retried.
    fn uid_move_or_fallback(&mut self, uid_set: &str, dest: &str) -> Result<()> {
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

impl VerifiedReadMailbox<'_> {
    pub fn opened(&self) -> &OpenedMailbox {
        &self.opened
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.session.has_capability(cap)
    }

    pub fn uid_search(&mut self, query: &str) -> Result<HashSet<u32>> {
        self.session.uid_search(query)
    }

    /// Try `UID SORT (REVERSE DATE) UTF-8 <query>`. Returns
    /// [`SortOutcome::Unsupported`] when the server does not advertise `SORT`,
    /// [`SortOutcome::Rejected`] when the server rejects or sends an
    /// unparseable `SORT` response, or `Err` on transport failure.
    pub fn try_uid_sort(&mut self, query: &str) -> Result<SortOutcome> {
        if !self.session.has_capability("SORT") {
            return Ok(SortOutcome::Unsupported);
        }
        validate_query_literals(
            self.session.has_capability("LITERAL+"),
            self.session.has_capability("LITERAL-"),
            query,
        )?;
        let cmd = format!("UID SORT (REVERSE DATE) UTF-8 {query}");
        match self.session.run_command_and_read_response(&cmd) {
            Ok(data) => match parse_sort_response(&data) {
                Ok(uids) => Ok(SortOutcome::Sorted(uids)),
                Err(error) => Ok(SortOutcome::Rejected(error.to_string())),
            },
            Err(
                error @ (imap::error::Error::No(_)
                | imap::error::Error::Bad(_)
                | imap::error::Error::Parse(_)),
            ) => Ok(SortOutcome::Rejected(error.to_string())),
            Err(error) => Err(error).context("IMAP SORT failed"),
        }
    }

    pub fn gmail_message_ids(&mut self, uid_set: &str) -> Result<HashMap<u32, u64>> {
        self.session.gmail_message_ids(uid_set)
    }

    /// Fetch headers, flags, size, and internal date for `uid_set` using
    /// `BODY.PEEK`, dropping unsolicited `FETCH` responses for unrequested
    /// UIDs or responses without header data.
    ///
    /// Returns `(headers, had_invalid_uid)` where `had_invalid_uid` indicates
    /// whether any response carried a missing or zero UID.
    pub fn fetch_message_headers(
        &mut self,
        uid_set: &str,
        requested: &HashSet<u32>,
    ) -> Result<(Vec<FetchedHeader>, bool)> {
        let fetches = self
            .session
            .uid_fetch(
                uid_set,
                "(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)])",
            )
            .context("IMAP FETCH failed")?;

        let mut headers = Vec::new();
        let mut had_invalid_uid = false;
        for fetch in fetches.iter() {
            let uid = match fetch.uid {
                Some(u) if u > 0 => u,
                _ => {
                    had_invalid_uid = true;
                    continue;
                }
            };
            if !requested.contains(&uid) {
                continue;
            }
            let Some(header_bytes) = fetch.header() else {
                continue;
            };
            let flags = fetch.flags();
            headers.push(FetchedHeader {
                uid,
                header_bytes: header_bytes.to_vec(),
                size: fetch.size.unwrap_or(0),
                seen: has_system_flag(flags, Flag::Seen, "\\Seen"),
                answered: has_system_flag(flags, Flag::Answered, "\\Answered"),
                flagged: has_system_flag(flags, Flag::Flagged, "\\Flagged"),
                arrival: fetch.internal_date().map(|date| date.timestamp()),
            });
        }
        Ok((headers, had_invalid_uid))
    }

    /// Fetch only `Message-ID` header bytes for `uid_set` using `BODY.PEEK`,
    /// dropping unsolicited `FETCH` responses for unrequested UIDs or responses
    /// without header data.
    ///
    /// Returns `(headers, had_invalid_uid)` where `had_invalid_uid` indicates
    /// whether any response carried a missing or zero UID.
    pub fn fetch_message_id_headers(
        &mut self,
        uid_set: &str,
        requested: &HashSet<u32>,
    ) -> Result<(Vec<MessageIdHeader>, bool)> {
        let fetches = self
            .session
            .uid_fetch(uid_set, "(UID BODY.PEEK[HEADER.FIELDS (Message-ID)])")
            .context("IMAP FETCH failed")?;

        let mut headers = Vec::new();
        let mut had_invalid_uid = false;
        for fetch in fetches.iter() {
            let uid = match fetch.uid {
                Some(u) if u > 0 => u,
                _ => {
                    had_invalid_uid = true;
                    continue;
                }
            };
            if !requested.contains(&uid) {
                continue;
            }
            let Some(header_bytes) = fetch.header() else {
                continue;
            };
            headers.push((uid, header_bytes.to_vec()));
        }
        Ok((headers, had_invalid_uid))
    }

    /// Fetch full raw RFC 5322 message bodies for `uid_set` using
    /// `BODY.PEEK[]`, dropping unsolicited UIDs and responses without body
    /// bytes.
    pub fn fetch_raw_bodies(
        &mut self,
        uid_set: &str,
        requested: &HashSet<u32>,
    ) -> Result<Vec<MessageFetch>> {
        let fetches = self.session.uid_fetch(uid_set, "BODY.PEEK[]")?;
        Ok(fetches
            .iter()
            .filter_map(|fetch| {
                let uid = fetch.uid.filter(|uid| requested.contains(uid))?;
                let body = fetch.body()?;
                Some(MessageFetch {
                    uid: Some(uid),
                    body: Some(body.to_vec()),
                })
            })
            .collect())
    }
}

impl VerifiedWriteMailbox<'_> {
    /// The UIDs of `uid_set` that still exist in the selected mailbox. UID
    /// commands silently ignore missing UIDs, so actions run on and report
    /// only these. Server responses are intersected with `uid_set` so a
    /// non-compliant server returning extra UIDs cannot widen mutations.
    pub fn existing_uids(&mut self, uid_set: &str) -> Result<Vec<u32>> {
        let ranges = parse_uid_set_ranges(uid_set)?;
        let mut uids: Vec<u32> = self
            .session
            .uid_search(&format!("UID {uid_set}"))
            .context("IMAP SEARCH failed")?
            .into_iter()
            .filter(|&uid| {
                ranges
                    .iter()
                    .any(|&(start, end)| (start..=end).contains(&uid))
            })
            .collect();
        uids.sort_unstable();
        Ok(uids)
    }

    /// Move `uid_set` to a server-listed destination mailbox using `UID MOVE`
    /// or the verified `UIDPLUS` fallback (`COPY` + `STORE \Deleted` +
    /// `UID EXPUNGE`).
    pub fn move_uids(&mut self, uid_set: &str, dest: &ListedMailbox) -> Result<()> {
        self.session.uid_move_or_fallback(uid_set, dest.as_str())
    }

    /// Apply an IMAP `UID STORE` flag expression (such as `+FLAGS (\Seen)`) to
    /// `uid_set`.
    pub fn store_flags(&mut self, uid_set: &str, op: &str) -> Result<()> {
        self.session.uid_store(uid_set, op)?;
        Ok(())
    }
}

/// Parse an RFC 3501 `nz-number` (`digit-nz *DIGIT`): non-empty ASCII digits
/// with no leading `'0'` or `'+'`.
fn parse_nz_uid(token: &str) -> Option<u32> {
    let bytes = token.as_bytes();
    if bytes.is_empty()
        || !(b'1'..=b'9').contains(&bytes[0])
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    token.parse::<u32>().ok()
}

/// Parse an explicit numeric IMAP UID set (`1,3:5,9`) into inclusive ranges,
/// rejecting empty, zero, wildcard (`*`), leading `+`/`0`, or malformed entries.
fn parse_uid_set_ranges(uid_set: &str) -> Result<Vec<(u32, u32)>> {
    if uid_set.is_empty() {
        bail!("Invalid UID set: must not be empty");
    }
    let mut ranges = Vec::new();
    for part in uid_set.split(',') {
        let range = if let Some((left, right)) = part.split_once(':') {
            let start =
                parse_nz_uid(left).ok_or_else(|| anyhow::anyhow!("Invalid UID set range"))?;
            let end =
                parse_nz_uid(right).ok_or_else(|| anyhow::anyhow!("Invalid UID set range"))?;
            (start.min(end), start.max(end))
        } else {
            let uid =
                parse_nz_uid(part).ok_or_else(|| anyhow::anyhow!("Invalid UID in UID set"))?;
            (uid, uid)
        };
        ranges.push(range);
    }
    Ok(ranges)
}

#[cfg(feature = "integration-tests")]
impl ImapSession {
    /// Integration-test fixture helper: create a mailbox.
    pub fn test_create_mailbox(&mut self, mailbox: &str) -> Result<()> {
        self.create_mailbox(mailbox)
    }

    /// Integration-test fixture helper: SELECT a mailbox and run `UID SEARCH`.
    pub fn test_select_and_search(&mut self, mailbox: &str, query: &str) -> Result<HashSet<u32>> {
        self.select(mailbox)?;
        self.uid_search(query)
    }

    /// Integration-test fixture helper: SELECT a mailbox and return all UIDs.
    pub fn test_select_and_search_all(&mut self, mailbox: &str) -> Result<HashSet<u32>> {
        self.test_select_and_search(mailbox, "ALL")
    }

    /// Integration-test fixture helper: SELECT a mailbox and fetch flag names
    /// for the first message matching `uid_set`.
    pub fn test_select_and_fetch_flags(
        &mut self,
        mailbox: &str,
        uid_set: &str,
    ) -> Result<Vec<String>> {
        self.select(mailbox)?;
        let fetches = self.uid_fetch(uid_set, "FLAGS")?;
        let fetch = fetches
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no FETCH response for UID set {uid_set}"))?;
        Ok(fetch.flags().iter().map(ToString::to_string).collect())
    }

    /// Integration-test fixture helper: SELECT a mailbox and fetch body bytes
    /// and flag names for `uid` using `BODY.PEEK[]`.
    pub fn test_select_and_fetch_body_and_flags(
        &mut self,
        mailbox: &str,
        uid: u32,
    ) -> Result<(Vec<u8>, Vec<String>)> {
        self.select(mailbox)?;
        let fetches = self.uid_fetch(&uid.to_string(), "(UID FLAGS BODY.PEEK[])")?;
        let fetch = fetches
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no FETCH response for UID {uid}"))?;
        let body = fetch
            .body()
            .ok_or_else(|| anyhow::anyhow!("missing body for UID {uid}"))?
            .to_vec();
        let flags = fetch.flags().iter().map(ToString::to_string).collect();
        Ok((body, flags))
    }

    /// Integration-test fixture helper: SELECT a mailbox and fetch the
    /// `Message-ID` header bytes for `uid`.
    pub fn test_select_and_fetch_message_id_header(
        &mut self,
        mailbox: &str,
        uid: u32,
    ) -> Result<Vec<u8>> {
        self.select(mailbox)?;
        let fetches = self.uid_fetch(&uid.to_string(), "BODY.PEEK[HEADER.FIELDS (Message-ID)]")?;
        let fetch = fetches
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no FETCH response for UID {uid}"))?;
        Ok(fetch
            .header()
            .ok_or_else(|| anyhow::anyhow!("missing header for UID {uid}"))?
            .to_vec())
    }

    /// Integration-test fixture helper: SELECT a mailbox and move `uid_set` to
    /// `dest`.
    pub fn test_select_and_move_uids(
        &mut self,
        mailbox: &str,
        uid_set: &str,
        dest: &str,
    ) -> Result<()> {
        self.select(mailbox)?;
        self.uid_move_or_fallback(uid_set, dest)
    }

    /// Integration-test fixture helper: SELECT a mailbox and run `UID STORE`.
    pub fn test_select_and_store_flags(
        &mut self,
        mailbox: &str,
        uid_set: &str,
        op: &str,
    ) -> Result<()> {
        self.select(mailbox)?;
        self.uid_store(uid_set, op)?;
        Ok(())
    }
}

const MAX_LIST_LITERAL_BYTES: usize = 16 * 1024 * 1024;

fn trailing_literal_len(line: &[u8]) -> Result<Option<usize>> {
    let trimmed = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line);
    let Some(before_brace) = trimmed.strip_suffix(b"}") else {
        return Ok(None);
    };
    let Some(open) = before_brace.iter().rposition(|&b| b == b'{') else {
        return Ok(None);
    };
    let digits = &before_brace[open + 1..];
    if digits.is_empty() || !digits.iter().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let len_str = std::str::from_utf8(digits).expect("digits are ASCII");
    let len: usize = len_str
        .parse()
        .context("IMAP LIST literal length overflow")?;
    if len > MAX_LIST_LITERAL_BYTES {
        anyhow::bail!("IMAP LIST literal length {len} exceeds limit");
    }
    Ok(Some(len))
}

/// Rewrite a `* LIST (...) <delim> "<utf8>"\r\n` response line whose mailbox
/// name is a quoted UTF-8 string into an equivalent IMAP literal line so
/// `imap-proto 0.16` (whose quoted-char grammar allows only `0x01..=0x7F`) can
/// parse it verbatim.
fn rewrite_quoted_utf8_list_line(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.is_ascii() {
        return None;
    }
    let line = raw
        .strip_suffix(b"\r\n")
        .or_else(|| raw.strip_suffix(b"\n"))
        .unwrap_or(raw);
    if line.len() < 7 || !line[..7].eq_ignore_ascii_case(b"* LIST ") || !line.ends_with(b"\"") {
        return None;
    }

    let mut idx = 7usize;
    while idx < line.len() && line[idx] == b' ' {
        idx += 1;
    }
    if idx >= line.len() || line[idx] != b'(' {
        return None;
    }
    let close_attrs = line[idx..].iter().position(|&b| b == b')')?;
    idx += close_attrs + 1;
    if idx >= line.len() || line[idx] != b' ' {
        return None;
    }
    while idx < line.len() && line[idx] == b' ' {
        idx += 1;
    }

    // Delimiter: NIL or quoted string.
    if line[idx..].len() >= 3 && line[idx..idx + 3].eq_ignore_ascii_case(b"NIL") {
        idx += 3;
    } else if idx < line.len() && line[idx] == b'"' {
        idx += 1;
        let mut closed = false;
        while idx < line.len() {
            match line[idx] {
                b'\\' if idx + 1 < line.len() && matches!(line[idx + 1], b'\\' | b'"') => {
                    idx += 2;
                }
                b'\\' => return None,
                b'"' => {
                    idx += 1;
                    closed = true;
                    break;
                }
                _ => idx += 1,
            }
        }
        if !closed {
            return None;
        }
    } else {
        return None;
    }

    if idx >= line.len() || line[idx] != b' ' {
        return None;
    }
    while idx < line.len() && line[idx] == b' ' {
        idx += 1;
    }

    let name_start = idx;
    let quoted = &line[name_start..];
    if quoted.len() < 2 || quoted.first() != Some(&b'"') || quoted.last() != Some(&b'"') {
        return None;
    }

    let inner = &quoted[1..quoted.len() - 1];
    let mut unescaped = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        match inner[i] {
            b'\\' if i + 1 < inner.len() && matches!(inner[i + 1], b'\\' | b'"') => {
                unescaped.push(inner[i + 1]);
                i += 2;
            }
            b'\\' | b'"' => return None,
            byte => {
                unescaped.push(byte);
                i += 1;
            }
        }
    }
    std::str::from_utf8(&unescaped).ok()?;

    let mut rewritten = Vec::with_capacity(line.len() + 16);
    rewritten.extend_from_slice(&line[..name_start]);
    rewritten.extend_from_slice(format!("{{{}}}\r\n", unescaped.len()).as_bytes());
    rewritten.extend_from_slice(&unescaped);
    rewritten.extend_from_slice(b"\r\n");
    Some(rewritten)
}

fn is_untagged_status_response(line: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 4] = [b"* OK ", b"* NO ", b"* BAD ", b"* PREAUTH "];
    PREFIXES.iter().any(|prefix| {
        line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix)
    })
}

fn list_over_transport<S: Read + Write>(
    session: &mut Session<SharedTransport<S>>,
    transport: &SharedTransport<S>,
) -> Result<Vec<u8>> {
    transport.begin_tag_capture();
    session
        .run_command(r#"LIST "" *"#)
        .context("Failed to send IMAP LIST")?;
    let tag = transport.take_captured_tag();
    if tag.is_empty() {
        anyhow::bail!("Failed to capture IMAP LIST command tag");
    }
    let tag_prefix = format!("{tag} ");
    let mut untagged = Vec::new();
    let mut resp = Vec::new();

    loop {
        resp.clear();
        let mut line_start = 0usize;
        if transport
            .read_line(&mut resp)
            .context("Failed to read IMAP LIST response")?
            == 0
        {
            anyhow::bail!("Unexpected EOF while reading LIST response");
        }

        // Classify tagged completions and untagged status responses before
        // looking for trailing IMAP literal markers; status text may end in `{N}`.
        if resp.starts_with(tag_prefix.as_bytes()) {
            let rest = &resp[tag_prefix.len()..];
            let status_end = rest
                .iter()
                .position(|&b| matches!(b, b' ' | b'\r' | b'\n'))
                .unwrap_or(rest.len());
            if rest[..status_end].eq_ignore_ascii_case(b"OK") {
                return Ok(untagged);
            }
            anyhow::bail!("IMAP LIST failed: {}", String::from_utf8_lossy(rest).trim());
        } else if resp.len() >= 6 && resp[..6].eq_ignore_ascii_case(b"* BYE ") {
            anyhow::bail!("Server closed connection (BYE) during LIST");
        } else if is_untagged_status_response(&resp) {
            continue;
        }

        while let Some(len) = trailing_literal_len(&resp[line_start..])? {
            let start = resp.len();
            resp.resize(start + len, 0);
            transport
                .read_exact(&mut resp[start..start + len])
                .context("Failed to read IMAP LIST literal")?;
            line_start = resp.len();
            if transport
                .read_line(&mut resp)
                .context("Failed to read IMAP LIST response")?
                == 0
            {
                anyhow::bail!("Unexpected EOF while reading LIST literal");
            }
        }

        if let Some(rewritten) = rewrite_quoted_utf8_list_line(&resp) {
            untagged.extend_from_slice(&rewritten);
        } else {
            untagged.extend_from_slice(&resp);
        }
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

impl ImapSession {
    pub(crate) fn append_draft_bytes(&mut self, folder: &str, bytes: &[u8]) -> AppendAttempt {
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

    pub(crate) fn examine_draft_folder(&mut self, folder: &str) -> Result<()> {
        self.examine(folder)
            .map(|_| ())
            .map_err(|_| anyhow::anyhow!("Failed to examine the Drafts destination"))
    }

    pub(crate) fn search_message_id_uids(&mut self, message_id: &str) -> Result<Vec<u32>> {
        let query = format!("HEADER Message-ID {}", imap_quote(message_id));
        let mut uids = self
            .uid_search(&query)
            .map_err(|_| anyhow::anyhow!("Failed to search for the saved draft identity"))?
            .into_iter()
            .collect::<Vec<_>>();
        uids.sort_unstable();
        Ok(uids)
    }

    pub(crate) fn fetch_message_id_header_raw(&mut self, uid: u32) -> Result<Vec<HeaderFetch>> {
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
    validate_folder_name(mailbox)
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

/// IMAP flag names are case-insensitive, but the imap crate only maps the
/// canonical spellings to system variants; others arrive as `Flag::Custom`.
fn has_system_flag(flags: &[Flag<'_>], wanted: Flag<'_>, name: &str) -> bool {
    flags.iter().any(|flag| {
        *flag == wanted || matches!(flag, Flag::Custom(custom) if custom.eq_ignore_ascii_case(name))
    })
}

/// Parse SORT response bytes into a Vec of UIDs (preserving server order).
fn parse_sort_response(data: &[u8]) -> Result<Vec<u32>> {
    let mut uids = Vec::new();
    let mut rest = data;

    while !rest.is_empty() {
        let (remaining, response) = imap_proto::parser::parse_response(rest)
            .map_err(|_| anyhow::anyhow!("Unexpected SORT response format"))?;
        match response {
            imap_proto::Response::MailboxData(imap_proto::MailboxDatum::Sort(ids)) => {
                uids.extend(ids.into_iter().filter(|&uid| uid != 0));
            }
            imap_proto::Response::Done { status, .. } => match status {
                imap_proto::Status::Ok => {}
                imap_proto::Status::No | imap_proto::Status::Bad | imap_proto::Status::Bye => {
                    bail!("SORT command rejected by server");
                }
                _ => bail!("Unexpected SORT status"),
            },
            imap_proto::Response::Data {
                status: imap_proto::Status::Bye,
                ..
            } => {
                bail!("Server sent BYE during SORT");
            }
            _ => {}
        }
        rest = remaining;
    }

    Ok(uids)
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
    connect_with_timeouts(host, port, tls, user, pass, ImapTimeouts::default())
}

pub fn connect_with_timeouts(
    host: &str,
    port: u16,
    tls: bool,
    user: &str,
    pass: &str,
    timeouts: ImapTimeouts,
) -> Result<ImapSession> {
    if timeouts.connect.is_zero() || timeouts.io.is_zero() {
        bail!("IMAP timeouts must be greater than 0 seconds");
    }
    ensure_secure_transport(host, tls)?;

    let (mut session, greeting) = if tls {
        let tls_connector = native_tls::TlsConnector::builder()
            .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
            .danger_accept_invalid_certs(false)
            .danger_accept_invalid_hostnames(false)
            .build()
            .context("Failed to create TLS connector")?;
        let tcp = connect_tcp(host, port, timeouts.connect, timeouts.io, false)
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
        let tcp = connect_tcp(host, port, timeouts.connect, timeouts.io, true)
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
            session.append_draft_bytes("Drafts", b"body"),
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
            session.append_draft_bytes("Drafts", b"body"),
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
            session.append_draft_bytes("Drafts \"2026\"\\saved", b"body"),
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
    fn connect_with_timeouts_rejects_zero_duration() {
        let err = connect_with_timeouts(
            "127.0.0.1",
            1143,
            false,
            "u",
            "p",
            ImapTimeouts {
                connect: Duration::ZERO,
                io: Duration::from_secs(1),
            },
        )
        .err()
        .expect("zero connect timeout should fail");
        assert!(err.to_string().contains("greater than 0"), "{err}");

        let err = connect_with_timeouts(
            "127.0.0.1",
            1143,
            false,
            "u",
            "p",
            ImapTimeouts {
                connect: Duration::from_secs(1),
                io: Duration::ZERO,
            },
        )
        .err()
        .expect("zero io timeout should fail");
        assert!(err.to_string().contains("greater than 0"), "{err}");
    }

    #[test]
    fn connect_with_timeouts_enforces_short_io_deadline_on_stalled_greeting() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = rx.recv();
        });

        let started = Instant::now();
        let result = connect_with_timeouts(
            "127.0.0.1",
            port,
            false,
            "u",
            "p",
            ImapTimeouts::uniform(Duration::from_millis(150)),
        );
        let elapsed = started.elapsed();
        drop(tx);
        server.join().unwrap();

        let err = result.err().expect("stalled greeting should time out");
        assert!(
            format!("{err:#}").contains("greeting"),
            "unexpected error: {err:#}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "expected prompt timeout, took {elapsed:?}"
        );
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
            session.append_draft_bytes("Drafts", b"body"),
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
            session.append_draft_bytes("Drafts", b"body"),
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
            assert!(session.quota_resources(bad).is_err());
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

    #[test]
    fn parse_sort_response_basic() {
        let data = b"* SORT 5 3 1\r\nA001 OK SORT completed\r\n";
        let uids = parse_sort_response(data).unwrap();
        assert_eq!(uids, vec![5, 3, 1]);
    }

    #[test]
    fn parse_sort_response_empty() {
        let data = b"A001 OK SORT completed\r\n";
        let uids = parse_sort_response(data).unwrap();
        assert!(uids.is_empty());
    }

    #[test]
    fn parse_sort_response_server_error() {
        let data = b"A001 BAD Unknown command\r\n";
        assert!(parse_sort_response(data).is_err());
        let data = b"A001 NO SORT not supported\r\n";
        assert!(parse_sort_response(data).is_err());
    }

    #[test]
    fn parse_sort_response_ok_with_bad_substring() {
        // "BADCHARSET" contains "BAD" but the status token is "OK"
        let data = b"* SORT 1 2 3\r\nA001 OK [BADCHARSET] Completed\r\n";
        let uids = parse_sort_response(data).unwrap();
        assert_eq!(uids, vec![1, 2, 3]);
    }

    #[test]
    fn parse_sort_response_handles_case_insensitivity_and_zero_uid() {
        let data = b"* 5 EXISTS\r\n* sort 0 42 7 0\r\nA001 OK SORT completed\r\n";
        assert_eq!(parse_sort_response(data).unwrap(), vec![42, 7]);
        assert!(parse_sort_response(b"* BYE closing\r\n").is_err());
    }

    #[test]
    fn system_flags_match_case_insensitively() {
        let flags = [Flag::Custom("\\SEEN".into()), Flag::Answered];
        assert!(has_system_flag(&flags, Flag::Seen, "\\Seen"));
        assert!(has_system_flag(&flags, Flag::Answered, "\\Answered"));
        assert!(!has_system_flag(&flags, Flag::Flagged, "\\Flagged"));
    }

    fn scripted_caps_session<F>(caps: &str, handler: F) -> (ImapSession, thread::JoinHandle<()>)
    where
        F: FnOnce(&mut BufReader<TcpStream>, &mut TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let caps = caps.to_string();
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
                "* CAPABILITY {caps}\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();

            handler(&mut reader, &mut stream);
        });
        let session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        (session, server)
    }

    #[test]
    fn try_uid_sort_propagates_transport_errors_and_classifies_rejections() {
        let inbox = ListedMailbox::from_listed("INBOX".into()).unwrap();

        let (mut session, server) = scripted_caps_session("IMAP4rev1 SORT", |reader, stream| {
            let examine = read_command(reader);
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
            let _sort = read_command(reader);
            // Drop socket without sending tagged response -> transport error.
        });
        let mut mailbox = session.examine_listed(&inbox).unwrap();
        assert!(mailbox.try_uid_sort("ALL").is_err());
        server.join().unwrap();

        let (mut session, server) = scripted_caps_session("IMAP4rev1 SORT", |reader, stream| {
            let examine = read_command(reader);
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
            let sort = read_command(reader);
            writeln!(stream, "{} NO SORT disabled\r", command_tag(&sort)).unwrap();
        });
        let mut mailbox = session.examine_listed(&inbox).unwrap();
        assert!(matches!(
            mailbox.try_uid_sort("ALL").unwrap(),
            SortOutcome::Rejected(_)
        ));
        server.join().unwrap();

        let (mut session, server) = scripted_caps_session("IMAP4rev1", |reader, stream| {
            let examine = read_command(reader);
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
        });
        let mut mailbox = session.examine_listed(&inbox).unwrap();
        assert_eq!(
            mailbox.try_uid_sort("ALL").unwrap(),
            SortOutcome::Unsupported
        );
        server.join().unwrap();
    }

    #[test]
    fn verified_open_decodes_utf7_and_scopes_open_context() {
        let folder = ListedMailbox::from_listed("Envoy&AOk-s".to_string()).unwrap();
        let expected = NonZeroU32::new(42).unwrap();

        let (mut session, server) = scripted_caps_session("IMAP4rev1", |reader, stream| {
            let examine = read_command(reader);
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 99]\r\n{} OK [READ-ONLY] examined\r",
                command_tag(&examine)
            )
            .unwrap();
            let select = read_command(reader);
            writeln!(
                stream,
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 99]\r\n{} OK [READ-WRITE] selected\r",
                command_tag(&select)
            )
            .unwrap();
            let examine_fail = read_command(reader);
            writeln!(stream, "{} NO missing\r", command_tag(&examine_fail)).unwrap();
        });

        let examine_err = session
            .examine_verified(&folder, expected)
            .err()
            .expect("UIDVALIDITY mismatch must fail");
        let examine_msg = format!("{examine_err:#}");
        assert!(examine_msg.contains("Envoyés"), "{examine_msg}");
        assert!(!examine_msg.contains("Envoy&AOk-s"), "{examine_msg}");
        assert!(!examine_msg.contains("Failed to examine"), "{examine_msg}");

        let select_err = session
            .select_verified(&folder, expected)
            .err()
            .expect("UIDVALIDITY mismatch must fail");
        let select_msg = format!("{select_err:#}");
        assert!(select_msg.contains("Envoyés"), "{select_msg}");
        assert!(!select_msg.contains("Envoy&AOk-s"), "{select_msg}");
        assert!(!select_msg.contains("Failed to select"), "{select_msg}");

        let open_err = session
            .examine_verified(&folder, expected)
            .err()
            .expect("NO on EXAMINE must fail");
        let open_msg = format!("{open_err:#}");
        assert!(
            open_msg.contains("Failed to examine 'Envoyés'"),
            "{open_msg}"
        );

        server.join().unwrap();
    }

    #[test]
    fn existing_uids_filters_unrequested_server_uids_and_rejects_invalid_sets() {
        let inbox = ListedMailbox::from_listed("INBOX".to_string()).unwrap();
        let expected = NonZeroU32::new(7).unwrap();

        let (mut session, server) = scripted_caps_session("IMAP4rev1", |reader, stream| {
            let select = read_command(reader);
            writeln!(
                stream,
                "* 10 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{} OK [READ-WRITE] selected\r",
                command_tag(&select)
            )
            .unwrap();

            let search1 = read_command(reader);
            assert!(search1.contains("UID SEARCH UID 5"), "{search1}");
            writeln!(
                stream,
                "* SEARCH 99 5 100\r\n{} OK search\r",
                command_tag(&search1)
            )
            .unwrap();

            let search2 = read_command(reader);
            assert!(search2.contains("UID SEARCH UID 10:12,20"), "{search2}");
            writeln!(
                stream,
                "* SEARCH 9 10 12 13 20 21\r\n{} OK search\r",
                command_tag(&search2)
            )
            .unwrap();
        });

        let mut mailbox = session.select_verified(&inbox, expected).unwrap();

        // Run before the live server reads `search1`: any unintended wire write
        // would desynchronize `search1` and fail the server assertion too.
        for invalid in [
            "", "0", "1:*", "*", "5,", "5:0", "abc", "+5", "+1:+5", "05", "1:05",
        ] {
            assert!(
                parse_uid_set_ranges(invalid).is_err(),
                "expected parse_uid_set_ranges to reject {invalid:?}"
            );
            let err = mailbox.existing_uids(invalid).expect_err(&format!(
                "expected invalid UID set to be rejected: {invalid:?}"
            ));
            assert!(
                err.to_string().contains("Invalid UID"),
                "unexpected error for {invalid:?}: {err:#}"
            );
        }

        assert_eq!(mailbox.existing_uids("5").unwrap(), vec![5]);
        assert_eq!(mailbox.existing_uids("10:12,20").unwrap(), vec![10, 12, 20]);

        server.join().unwrap();
    }

    #[test]
    fn fetch_message_id_headers_requests_only_message_id_and_tracks_invalid_uids() {
        let inbox = ListedMailbox::from_listed("INBOX".into()).unwrap();
        let hdr = b"Message-ID: <abc@example.com>\r\n\r\n";

        let (mut session, server) = scripted_session(move |reader, stream| {
            let examine = read_command(reader);
            assert!(examine.contains("EXAMINE "), "{examine}");
            writeln!(
                stream,
                "* 3 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{} OK [READ-ONLY] examine\r",
                command_tag(&examine)
            )
            .unwrap();

            // Fetch 1: UID 0 (invalid) + unrequested UID 99 + requested UID 5.
            let fetch1 = read_command(reader);
            assert!(
                fetch1.contains("(UID BODY.PEEK[HEADER.FIELDS (Message-ID)])"),
                "{fetch1}"
            );
            assert!(!fetch1.contains("Subject"), "{fetch1}");
            assert!(!fetch1.contains("RFC822.SIZE"), "{fetch1}");
            assert!(!fetch1.contains("FLAGS"), "{fetch1}");
            for (seq, uid_attr) in [(1, "UID 0 "), (2, "UID 99 "), (3, "UID 5 ")] {
                write!(
                    stream,
                    "* {seq} FETCH ({uid_attr}BODY[HEADER.FIELDS (Message-ID)] {{{len}}}\r\n",
                    len = hdr.len()
                )
                .unwrap();
                stream.write_all(hdr).unwrap();
                write!(stream, ")\r\n").unwrap();
            }
            writeln!(stream, "{} OK fetched\r", command_tag(&fetch1)).unwrap();

            // Fetch 2: missing UID attribute (independent of UID 0) + requested UID 5.
            let fetch2 = read_command(reader);
            assert!(
                fetch2.contains("(UID BODY.PEEK[HEADER.FIELDS (Message-ID)])"),
                "{fetch2}"
            );
            for (seq, uid_attr) in [(1, ""), (2, "UID 5 ")] {
                write!(
                    stream,
                    "* {seq} FETCH ({uid_attr}BODY[HEADER.FIELDS (Message-ID)] {{{len}}}\r\n",
                    len = hdr.len()
                )
                .unwrap();
                stream.write_all(hdr).unwrap();
                write!(stream, ")\r\n").unwrap();
            }
            writeln!(stream, "{} OK fetched\r", command_tag(&fetch2)).unwrap();

            // Fetch 3: only valid requested UID 5 and unrequested UID 99.
            let fetch3 = read_command(reader);
            for (seq, uid_attr) in [(1, "UID 99 "), (2, "UID 5 ")] {
                write!(
                    stream,
                    "* {seq} FETCH ({uid_attr}BODY[HEADER.FIELDS (Message-ID)] {{{len}}}\r\n",
                    len = hdr.len()
                )
                .unwrap();
                stream.write_all(hdr).unwrap();
                write!(stream, ")\r\n").unwrap();
            }
            writeln!(stream, "{} OK fetched\r", command_tag(&fetch3)).unwrap();
        });

        let mut mailbox = session.examine_listed(&inbox).unwrap();
        let requested = HashSet::from([5]);

        let (headers, had_invalid_uid) = mailbox.fetch_message_id_headers("5", &requested).unwrap();
        assert!(had_invalid_uid, "UID 0 must set had_invalid_uid");
        assert_eq!(headers, vec![(5, hdr.to_vec())]);

        let (headers, had_invalid_uid) = mailbox.fetch_message_id_headers("5", &requested).unwrap();
        assert!(had_invalid_uid, "missing UID must set had_invalid_uid");
        assert_eq!(headers, vec![(5, hdr.to_vec())]);

        let (headers, had_invalid_uid) = mailbox.fetch_message_id_headers("5", &requested).unwrap();
        assert!(
            !had_invalid_uid,
            "unrequested UID 99 must not set had_invalid_uid"
        );
        assert_eq!(headers, vec![(5, hdr.to_vec())]);

        server.join().unwrap();
    }

    fn scripted_create_session<F>(caps: &str, handler: F) -> (ImapSession, thread::JoinHandle<()>)
    where
        F: FnOnce(&mut BufReader<TcpStream>, &mut TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let caps = caps.to_string();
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
                "* CAPABILITY {caps}\r\n{} OK capabilities\r\n",
                command_tag(&capability)
            )
            .unwrap();

            if caps.contains("ENABLE") && caps.contains("UTF8=ACCEPT") {
                let enable = read_command(&mut reader);
                assert!(enable.ends_with(" ENABLE UTF8=ACCEPT\r\n"), "{enable}");
                write!(
                    stream,
                    "* ENABLED UTF8=ACCEPT\r\n{} OK enabled\r\n",
                    command_tag(&enable)
                )
                .unwrap();
            }

            handler(&mut reader, &mut stream);
        });

        let session = connect("127.0.0.1", port, false, "user", "password").unwrap();
        (session, server)
    }

    #[test]
    fn wire_create_name_respects_rfc3501_utf7_and_utf8_accept() {
        let (session, server) = scripted_create_session("IMAP4rev1 LITERAL+", |_, _| {});
        assert_eq!(
            session.wire_create_name("Archive/2026").unwrap(),
            "Archive/2026"
        );
        assert_eq!(session.wire_create_name("Café").unwrap(), "Caf&AOk-");
        assert_eq!(session.wire_create_name("Caf&AOk-").unwrap(), "Caf&AOk-");
        assert_eq!(session.wire_create_name("R&D").unwrap(), "R&-D");
        assert_eq!(session.wire_create_name("R&-D").unwrap(), "R&-D");
        assert!(session.wire_create_name("").is_err());
        assert!(session.wire_create_name("Bad\r\nName").is_err());
        drop(session);
        server.join().unwrap();

        let (session, server) =
            scripted_create_session("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+", |_, _| {});
        assert_eq!(session.wire_create_name("Café").unwrap(), "Café");
        assert_eq!(session.wire_create_name("R&D").unwrap(), "R&D");
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn create_mailbox_sends_create_and_propagates_no() {
        let (mut session, server) =
            scripted_create_session("IMAP4rev1 LITERAL+", |reader, stream| {
                let first = read_command(reader);
                assert!(
                    first.contains("CREATE \"Archive\"") || first.contains("CREATE Archive"),
                    "{first}"
                );
                writeln!(stream, "{} OK created\r", command_tag(&first)).unwrap();

                let second = read_command(reader);
                assert!(
                    second.contains("CREATE \"Caf&AOk-\"") || second.contains("CREATE Caf&AOk-"),
                    "{second}"
                );
                writeln!(stream, "{} OK created\r", command_tag(&second)).unwrap();

                let third = read_command(reader);
                writeln!(stream, "{} NO already exists\r", command_tag(&third)).unwrap();
            });
        session.create_mailbox("Archive").unwrap();
        session.create_mailbox("Caf&AOk-").unwrap();
        let err = session.create_mailbox("Archive").unwrap_err().to_string();
        assert!(err.contains("IMAP CREATE failed"), "{err}");
        drop(session);
        server.join().unwrap();

        let (mut session, server) =
            scripted_create_session("IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+", |reader, stream| {
                let cmd = read_command(reader);
                assert!(
                    cmd.contains("CREATE \"Café\"") || cmd.contains("CREATE Café"),
                    "{cmd}"
                );
                writeln!(stream, "{} OK created\r", command_tag(&cmd)).unwrap();
            });
        session.create_mailbox("Café").unwrap();
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn rewrite_quoted_utf8_list_line_handles_utf8_escapes_and_skips_ascii_or_invalid() {
        let simple =
            rewrite_quoted_utf8_list_line(b"* LIST (\\HasNoChildren) \"/\" \"Caf\xc3\xa9\"\r\n")
                .unwrap();
        assert_eq!(
            simple,
            b"* LIST (\\HasNoChildren) \"/\" {5}\r\nCaf\xc3\xa9\r\n"
        );

        let escaped =
            rewrite_quoted_utf8_list_line(b"* LIST () NIL \"A\\\"Caf\xc3\xa9\\\\B\"\r\n").unwrap();
        assert_eq!(escaped, b"* LIST () NIL {9}\r\nA\"Caf\xc3\xa9\\B\r\n");

        assert!(rewrite_quoted_utf8_list_line(b"* LIST () \"/\" \"Archive\"\r\n").is_none());
        assert!(rewrite_quoted_utf8_list_line(b"* LIST () \"/\" \"bad\xff\"\r\n").is_none());
        assert!(rewrite_quoted_utf8_list_line(b"* LIST () \"/\" \"a\"extra\"\r\n").is_none());
        assert!(rewrite_quoted_utf8_list_line(b"* LIST () \"/\" \"Caf\xc3\xa9\\Q\"\r\n").is_none());
        assert!(parse_list_response(b"* LIST () \"/\" \"Caf\xc3\xa9\\Q\"\r\n").is_err());
    }

    #[test]
    fn list_all_ignores_brace_suffix_in_status_and_tagged_completion() {
        let (mut session, server) = scripted_create_session(
            "IMAP4rev1 LITERAL+",
            |reader, stream| {
                let first = read_command(reader);
                assert!(first.contains(r#"LIST "" *"#), "{first}");
                write!(
                    stream,
                    "* OK status {{99}}\r\n* LIST () \"/\" \"INBOX\"\r\n{} OK LIST completed {{12}}\r\n",
                    command_tag(&first)
                )
                .unwrap();
            },
        );
        let listed = session.list_all().unwrap();
        let names: Vec<_> = listed.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["INBOX"]);
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn list_all_parses_quoted_and_literal_utf8_and_propagates_no() {
        let (mut session, server) = scripted_create_session(
            "IMAP4rev1 ENABLE UTF8=ACCEPT LITERAL+",
            |reader, stream| {
                let first = read_command(reader);
                assert!(first.contains(r#"LIST "" *"#), "{first}");
                let cafe = "Café";
                write!(
                    stream,
                    "* LIST () \"/\" \"{cafe}\"\r\n* LIST () \"/\" {{{len}}}\r\n{cafe}2\r\n{} OK listed\r\n",
                    command_tag(&first),
                    len = cafe.len() + 1
                )
                .unwrap();

                let second = read_command(reader);
                writeln!(stream, "{} NO denied\r", command_tag(&second)).unwrap();
            },
        );
        let listed = session.list_all().unwrap();
        let names: Vec<_> = listed.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Café", "Café2"]);
        let err = session.list_all().unwrap_err().to_string();
        assert!(err.contains("IMAP LIST failed"), "{err}");
        drop(session);
        server.join().unwrap();
    }
}
