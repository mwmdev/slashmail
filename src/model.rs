//! Shared domain DTOs and IMAP wire-validation primitives.
//!
//! This is Layer 1 of the module DAG: it depends only on `crate::utf7` and
//! standard/value crates, never on IMAP transport, config, or feature modules.

use anyhow::{bail, Result};
use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

pub const NON_ASCII_SEARCH_UNSUPPORTED: &str =
    "Non-ASCII search requires server support for LITERAL+ or LITERAL-";
pub const LONG_LITERAL_UNSUPPORTED: &str =
    "Non-ASCII search terms over 4096 bytes require server support for LITERAL+";

/// Largest non-synchronizing literal a LITERAL- server accepts (RFC 7888 §5).
pub(crate) const LITERAL_MINUS_MAX: usize = 4096;

/// How far a Date header may run ahead of arrival before it is capped.
pub const ARRIVAL_SLACK_SECS: i64 = 86_400;

#[derive(Clone, Debug, serde::Serialize)]
pub struct MessageRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub uid: u32,
    pub folder: Option<String>,
    pub from: String,
    pub subject: String,
    pub date: String,
    pub timestamp: i64,
    pub size: u32,
    pub message_id: Option<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    /// UIDVALIDITY of the mailbox the UID was searched in. Internal only:
    /// UID actions refuse to run if the mailbox identity has changed.
    #[serde(skip)]
    pub uid_validity: Option<u32>,
    /// Proven server-listed mailbox captured when the row was searched.
    /// Internal only: prevents external callers from forging a [`ListedMailbox`]
    /// via the public `folder` field.
    #[serde(skip)]
    pub(crate) listed_folder: Option<ListedMailbox>,
    /// Gmail's `X-GM-MSGID`, fetched for multi-folder results so a message
    /// listed under several labels is shown once. Internal only.
    #[serde(skip)]
    pub gmail_msgid: Option<u64>,
    /// INTERNALDATE (arrival) as Unix seconds. Internal only.
    #[serde(skip)]
    pub arrival: Option<i64>,
}

impl MessageRow {
    /// The time messages are ordered by when slashmail sorts them: the Date
    /// header, but never more than a day after the message arrived, so a
    /// wrong or forged future date cannot pin a message to the top (and
    /// date-narrowed searches stay exact on servers that filter by
    /// arrival). An undated message sorts last.
    pub fn sort_time(&self) -> i64 {
        match self.arrival {
            Some(arrival) => self.timestamp.min(arrival + ARRIVAL_SLACK_SECS),
            None => self.timestamp,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BodyFormat {
    #[default]
    Plain,
    Html,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxListing {
    pub name: String,
    pub attributes: Vec<String>,
    /// Hierarchy delimiter from LIST (`/` or `.`); `None` for a flat
    /// namespace.
    pub delimiter: Option<String>,
}

impl MailboxListing {
    /// `\Noselect` and `\NonExistent` (RFC 5258) mailboxes cannot be opened,
    /// such as Gmail's `[Gmail]` container.
    pub fn is_selectable(&self) -> bool {
        !self.has_attribute("\\Noselect") && !self.has_attribute("\\NonExistent")
    }

    pub fn has_attribute(&self, expected: &str) -> bool {
        self.attributes
            .iter()
            .any(|attribute| attribute.eq_ignore_ascii_case(expected))
    }

    /// Whether `other` is nested inside this mailbox (`Trash/Old` in
    /// `Trash`).
    pub fn contains(&self, other: &MailboxListing) -> bool {
        self.delimiter
            .as_deref()
            .filter(|delimiter| !delimiter.is_empty())
            .is_some_and(|delimiter| {
                other
                    .name
                    .strip_prefix(&self.name)
                    .is_some_and(|rest| rest.starts_with(delimiter))
            })
    }

    /// The listed mailbox a user-supplied name refers to: an exact match
    /// (INBOX case-insensitively), else the one listed under the name's
    /// modified UTF-7 encoding. `Envoyés`, `Envoy&AOk-s`, `R&D` (listed as
    /// `R&-D`), and names a server lists in raw UTF-8 all resolve.
    pub fn find<'a>(mailboxes: &'a [MailboxListing], requested: &str) -> Option<&'a Self> {
        mailboxes
            .iter()
            .find(|mailbox| same_mailbox(&mailbox.name, requested))
            .or_else(|| {
                let encoded = crate::utf7::encode(requested);
                mailboxes.iter().find(|mailbox| mailbox.name == encoded)
            })
    }

    /// Convert this server-listed mailbox entry into a verified [`ListedMailbox`].
    pub(crate) fn to_listed_mailbox(&self) -> Result<ListedMailbox> {
        ListedMailbox::from_listed(self.name.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendAttempt {
    Saved { uid: Option<u32> },
    SavedWithInvalidUidSet,
    PreLiteralFailure,
    Rejected,
    Indeterminate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderFetch {
    pub uid: Option<u32>,
    pub header: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageFetch {
    pub uid: Option<u32>,
    pub body: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxCounts {
    pub messages: Option<u32>,
    pub unseen: Option<u32>,
    pub recent: Option<u32>,
}

/// A mailbox name validated free of control chars and non-empty.
/// May represent a server-unlisted mailbox for read-only `source_folder()` fallback.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValidatedMailbox(String);

impl ValidatedMailbox {
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        validate_folder_name(&name)?;
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Deref for ValidatedMailbox {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for ValidatedMailbox {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ValidatedMailbox {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ValidatedMailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for ValidatedMailbox {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ValidatedMailbox {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// A mailbox name proved to come from the server's `LIST "" *` response.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListedMailbox(String);

impl ListedMailbox {
    pub(crate) fn from_listed(name: String) -> Result<Self> {
        validate_folder_name(&name)?;
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    pub fn into_validated(self) -> ValidatedMailbox {
        ValidatedMailbox(self.0)
    }
}

impl Deref for ListedMailbox {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for ListedMailbox {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ListedMailbox {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ListedMailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for ListedMailbox {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ListedMailbox {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for ListedMailbox {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

/// Owned metadata extracted from an IMAP FETCH response (free of protocol crate types).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedHeader {
    pub uid: u32,
    pub header_bytes: Vec<u8>,
    pub size: u32,
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    pub arrival: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedMailbox {
    pub uid_validity: Option<u32>,
    pub exists: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaResource {
    pub name: String,
    pub used: u64,
    pub limit: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SortOutcome {
    Sorted(Vec<u32>),
    Unsupported,
    Rejected(String),
}

/// Strip CRLF and control chars to prevent IMAP command injection.
pub(crate) fn sanitize_imap_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Escape a string for use inside IMAP quoted strings (RFC 9051 §4.3).
pub fn imap_quote(s: &str) -> String {
    let clean = sanitize_imap_text(s);
    let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Mailbox names are sent to the server unchanged; reject names that cannot
/// be sent safely instead of silently altering them.
pub fn validate_folder_name(folder: &str) -> Result<()> {
    if folder.is_empty() {
        bail!("Folder name must not be empty");
    }
    if folder.chars().any(char::is_control) {
        bail!("Folder name must not contain control characters");
    }
    Ok(())
}

/// Whether two mailbox names refer to the same mailbox: exact comparison,
/// except INBOX, which IMAP defines as case-insensitive.
pub fn same_mailbox(a: &str, b: &str) -> bool {
    a == b || (a.eq_ignore_ascii_case("INBOX") && b.eq_ignore_ascii_case("INBOX"))
}

/// Byte lengths of the `{N+}` literals in a built query. Terms are stripped
/// of control characters, so every CRLF ends a literal prefix; text after
/// the last CRLF is literal data or a quoted term, never a prefix.
pub(crate) fn literal_lengths(query: &str) -> impl Iterator<Item = usize> + '_ {
    let prefixes = query.rsplit_once("\r\n").map_or("", |(before, _)| before);
    prefixes.split("\r\n").filter_map(|before| {
        let (_, digits) = before.strip_suffix("+}")?.rsplit_once('{')?;
        digits.parse().ok()
    })
}

/// Pure capability check for built queries containing UTF-8 non-synchronizing
/// literals: any size with LITERAL+, at most 4096 bytes with LITERAL-.
pub fn validate_query_literals(
    has_literal_plus: bool,
    has_literal_minus: bool,
    query: &str,
) -> Result<()> {
    if query.is_ascii() || has_literal_plus {
        return Ok(());
    }
    if !has_literal_minus {
        bail!(NON_ASCII_SEARCH_UNSUPPORTED);
    }
    if literal_lengths(query).any(|length| length > LITERAL_MINUS_MAX) {
        bail!(LONG_LITERAL_UNSUPPORTED);
    }
    Ok(())
}
