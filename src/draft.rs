use std::collections::HashSet;

use anyhow::{anyhow, bail, Context, Result};
use lettre::message::{
    header, Attachment, Body, Mailbox, Message, MessageBuilder, MultiPart, SinglePart,
};
use mailparse::{addrparse_header, MailAddr, MailHeader, MailHeaderMap, ParsedMail};

use crate::read::decoded_text_body;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BodyFormat {
    #[default]
    Plain,
    Html,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftAttachment {
    pub filename: String,
    pub content_type: header::ContentType,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct NewDraftInput {
    pub sender: Mailbox,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    pub subject: String,
    pub body: String,
    pub format: BodyFormat,
}

#[derive(Clone, Debug)]
pub struct ReplyDraftInput<'a> {
    pub sender: Mailbox,
    pub source: &'a [u8],
    pub body: String,
    pub format: BodyFormat,
    pub quote_original: bool,
    pub sender_only: bool,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
}

#[derive(Clone, Debug)]
pub struct ComposedDraft {
    pub bytes: Vec<u8>,
    pub message_id: String,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    pub subject: String,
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
            .find(|mailbox| crate::search::same_mailbox(&mailbox.name, requested))
            .or_else(|| {
                let encoded = crate::utf7::encode(requested);
                mailboxes.iter().find(|mailbox| mailbox.name == encoded)
            })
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved { uid: u32 },
    SavedUidUnresolved,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DraftReceipt {
    pub account: String,
    pub folder: String,
    pub uid: u32,
    pub message_id: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
}

pub trait DraftMailboxSession {
    fn list_mailboxes(&mut self) -> Result<Vec<MailboxListing>>;
    fn append_draft(&mut self, folder: &str, bytes: &[u8]) -> AppendAttempt;
    fn select_mailbox(&mut self, folder: &str) -> Result<()>;
    fn search_message_id(&mut self, message_id: &str) -> Result<Vec<u32>>;
    fn fetch_message_id_header(&mut self, uid: u32) -> Result<Vec<HeaderFetch>>;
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

#[derive(Debug)]
struct ReplyContext {
    to: Vec<Mailbox>,
    cc: Vec<Mailbox>,
    subject: String,
    in_reply_to: Option<String>,
    references: Option<String>,
    attribution: String,
    quoted_text: Option<String>,
}

struct MessageInput {
    sender: Mailbox,
    to: Vec<Mailbox>,
    cc: Vec<Mailbox>,
    bcc: Vec<Mailbox>,
    subject: String,
    body: String,
    format: BodyFormat,
    in_reply_to: Option<String>,
    references: Option<String>,
    attachments: Vec<DraftAttachment>,
}

pub fn parse_mailbox(value: &str, field: &str) -> Result<Mailbox> {
    validate_header_text(value, field)?;
    let mailbox = value
        .parse::<Mailbox>()
        .with_context(|| format!("Invalid {field} mailbox"))?;
    validate_mailbox(&mailbox, field)?;
    Ok(mailbox)
}

pub fn resolve_destination(
    command_override: Option<&str>,
    configured: Option<&str>,
    mailboxes: &[MailboxListing],
) -> Result<String> {
    let requested = command_override.or(configured);
    if let Some(requested) = requested {
        validate_header_text(requested, "Drafts folder")?;
        return match MailboxListing::find(mailboxes, requested) {
            Some(mailbox) if mailbox.is_selectable() => Ok(mailbox.name.clone()),
            _ => bail!("Drafts folder '{requested}' does not exist or is not selectable"),
        };
    }

    let candidates = mailboxes
        .iter()
        .filter(|mailbox| mailbox.is_selectable() && mailbox.has_attribute("\\Drafts"))
        .collect::<Vec<_>>();
    match candidates.as_slice() {
        [mailbox] => Ok(mailbox.name.clone()),
        [] => bail!(
            "No selectable server-designated Drafts folder found; use --drafts-folder or configure drafts_folder"
        ),
        _ => bail!(
            "Multiple selectable server-designated Drafts folders found; use --drafts-folder or configure drafts_folder"
        ),
    }
}

pub fn require_exact_source(fetches: Vec<MessageFetch>, requested_uid: u32) -> Result<Vec<u8>> {
    let mut matching = fetches
        .into_iter()
        .filter(|fetch| fetch.uid == Some(requested_uid) && fetch.body.is_some());
    let fetch = matching
        .next()
        .ok_or_else(|| anyhow!("Source message UID {requested_uid} was not found"))?;
    if matching.next().is_some() {
        bail!("Source message UID {requested_uid} returned more than one message");
    }
    Ok(fetch.body.expect("filtered to body.is_some()"))
}

pub fn save_composed_draft<F>(
    session: &mut dyn DraftMailboxSession,
    reconnect: F,
    folder: &str,
    draft: &ComposedDraft,
) -> Result<SaveOutcome>
where
    F: FnOnce() -> Result<Box<dyn DraftMailboxSession>>,
{
    match session.append_draft(folder, &draft.bytes) {
        AppendAttempt::Saved { uid: Some(uid) } => Ok(SaveOutcome::Saved { uid }),
        AppendAttempt::Saved { uid: None } | AppendAttempt::SavedWithInvalidUidSet => {
            match recover_uid(session, folder, &draft.message_id) {
                Ok(Some(uid)) => Ok(SaveOutcome::Saved { uid }),
                Ok(None) | Err(_) => Ok(SaveOutcome::SavedUidUnresolved),
            }
        }
        AppendAttempt::PreLiteralFailure => {
            bail!("Draft was not saved because APPEND failed before message upload")
        }
        AppendAttempt::Rejected => {
            bail!("Draft was rejected by the server and was not saved")
        }
        AppendAttempt::Indeterminate => {
            let mut recovery = match reconnect() {
                Ok(session) => session,
                Err(_) => return Ok(SaveOutcome::Unknown),
            };
            match recover_uid(recovery.as_mut(), folder, &draft.message_id) {
                Ok(Some(uid)) => Ok(SaveOutcome::Saved { uid }),
                Ok(None) | Err(_) => Ok(SaveOutcome::Unknown),
            }
        }
    }
}

pub fn recover_uid(
    session: &mut dyn DraftMailboxSession,
    folder: &str,
    message_id: &str,
) -> Result<Option<u32>> {
    session.select_mailbox(folder)?;
    let candidates = session.search_message_id(message_id)?;
    let mut exact = Vec::new();
    for uid in candidates {
        let fetches = session.fetch_message_id_header(uid)?;
        let mut headers = fetches.iter().filter_map(|fetch| {
            (fetch.uid == Some(uid))
                .then_some(fetch.header.as_deref())
                .flatten()
        });
        let Some(header) = headers.next() else {
            continue;
        };
        if headers.next().is_some() {
            continue;
        }
        if parsed_message_id(header).as_deref() == Some(message_id) {
            exact.push(uid);
        }
    }
    exact.sort_unstable();
    exact.dedup();
    Ok(match exact.as_slice() {
        [uid] => Some(*uid),
        _ => None,
    })
}

fn parsed_message_id(header: &[u8]) -> Option<String> {
    let (headers, _) = mailparse::parse_headers(header).ok()?;
    let values = headers.get_all_values("Message-ID");
    if values.len() != 1 {
        return None;
    }
    let ids = parse_message_ids_with_comments(&values[0])?;
    if ids.len() != 1 || !is_valid_message_id(&ids[0]) {
        return None;
    }
    Some(format!("<{}>", ids[0]))
}

pub fn render_receipt(receipt: &DraftReceipt) -> String {
    format!(
        "Draft saved: Account={} | Folder={} | UID={} | To={} | Cc={} | Bcc={} | Subject={}",
        sanitize_receipt_field(&receipt.account),
        crate::display::sanitize_folder_name(&receipt.folder),
        receipt.uid,
        render_receipt_list(&receipt.to),
        render_receipt_list(&receipt.cc),
        render_receipt_list(&receipt.bcc),
        sanitize_receipt_field(&receipt.subject),
    )
}

fn render_receipt_list(values: &[String]) -> String {
    sanitize_receipt_field(&values.join(", "))
}

pub fn sanitize_receipt_field(value: &str) -> String {
    crate::display::sanitize_terminal_field(value)
}

pub fn compose_new_draft(input: NewDraftInput) -> Result<ComposedDraft> {
    compose_new_draft_with_attachments(input, Vec::new())
}

pub fn compose_new_draft_with_attachments(
    input: NewDraftInput,
    attachments: Vec<DraftAttachment>,
) -> Result<ComposedDraft> {
    validate_mailbox(&input.sender, "sender")?;
    validate_mailboxes(&input.to, "To")?;
    validate_mailboxes(&input.cc, "Cc")?;
    validate_mailboxes(&input.bcc, "Bcc")?;
    validate_header_text(&input.subject, "subject")?;

    if input.to.is_empty() {
        bail!("At least one To recipient is required");
    }

    build_message(MessageInput {
        sender: input.sender,
        to: input.to,
        cc: input.cc,
        bcc: input.bcc,
        subject: input.subject,
        body: input.body,
        format: input.format,
        in_reply_to: None,
        references: None,
        attachments,
    })
}

pub fn compose_reply_draft(input: ReplyDraftInput<'_>) -> Result<ComposedDraft> {
    compose_reply_draft_with_attachments(input, Vec::new())
}

pub fn compose_reply_draft_with_attachments(
    input: ReplyDraftInput<'_>,
    attachments: Vec<DraftAttachment>,
) -> Result<ComposedDraft> {
    validate_mailbox(&input.sender, "sender")?;
    validate_mailboxes(&input.to, "To")?;
    validate_mailboxes(&input.cc, "Cc")?;
    validate_mailboxes(&input.bcc, "Bcc")?;
    let source = mailparse::parse_mail(input.source).context("Failed to parse reply source")?;
    let context = derive_reply_context(
        &source,
        &input.sender,
        input.quote_original,
        input.sender_only,
        input.to,
        input.cc,
    )?;
    let bcc = dedup_mailboxes(input.bcc);
    let body = compose_reply_body(
        &input.body,
        input.format,
        input
            .quote_original
            .then_some((context.attribution.as_str(), context.quoted_text.as_deref())),
    );

    build_message(MessageInput {
        sender: input.sender,
        to: context.to,
        cc: context.cc,
        bcc,
        subject: context.subject,
        body,
        format: input.format,
        in_reply_to: context.in_reply_to,
        references: context.references,
        attachments,
    })
}

fn build_message(input: MessageInput) -> Result<ComposedDraft> {
    let MessageInput {
        sender,
        to,
        cc,
        bcc,
        subject,
        body,
        format,
        in_reply_to,
        references,
        attachments,
    } = input;
    let mut builder = Message::builder()
        .from(sender)
        .subject(subject.clone())
        .date_now()
        .message_id(None)
        .keep_bcc();

    for mailbox in &to {
        builder = builder.to(mailbox.clone());
    }
    for mailbox in &cc {
        builder = builder.cc(mailbox.clone());
    }
    for mailbox in &bcc {
        builder = builder.bcc(mailbox.clone());
    }
    builder = add_thread_headers(builder, in_reply_to, references);

    let part = match format {
        BodyFormat::Plain => SinglePart::plain(body),
        BodyFormat::Html => SinglePart::html(body),
    };
    let message = if attachments.is_empty() {
        builder.singlepart(part)
    } else {
        let mut multipart = MultiPart::mixed().singlepart(part);
        for attachment in attachments {
            let body =
                Body::new_with_encoding(attachment.bytes, header::ContentTransferEncoding::Base64)
                    .map_err(|_| anyhow!("Failed to encode attachment body"))?;
            multipart = multipart.singlepart(
                Attachment::new(attachment.filename).body(body, attachment.content_type),
            );
        }
        builder.multipart(multipart)
    }
    .context("Failed to build draft message")?;
    let message_id = message
        .headers()
        .get::<header::MessageId>()
        .ok_or_else(|| anyhow!("Draft message is missing its generated Message-ID"))?
        .as_ref()
        .to_string();

    Ok(ComposedDraft {
        bytes: message.formatted(),
        message_id,
        to,
        cc,
        bcc,
        subject,
    })
}

fn add_thread_headers(
    mut builder: MessageBuilder,
    in_reply_to: Option<String>,
    references: Option<String>,
) -> MessageBuilder {
    if let Some(in_reply_to) = in_reply_to {
        builder = builder.in_reply_to(in_reply_to);
    }
    if let Some(references) = references {
        builder = builder.references(references);
    }
    builder
}

fn derive_reply_context(
    source: &ParsedMail<'_>,
    sender: &Mailbox,
    quote_original: bool,
    sender_only: bool,
    explicit_to: Vec<Mailbox>,
    explicit_cc: Vec<Mailbox>,
) -> Result<ReplyContext> {
    let from = parse_required_mailboxes(&source.headers.get_all_headers("From"), "From")?;
    let sender_key = address_key(sender);

    let mut to = Vec::new();
    let mut seen_to = HashSet::new();
    if explicit_to.is_empty() {
        let reply_to_headers = source.headers.get_all_headers("Reply-To");
        let primary = if reply_to_headers.is_empty() {
            from.clone()
        } else {
            parse_required_mailboxes(&reply_to_headers, "Reply-To")?
        };
        let source_to = if sender_only {
            Vec::new()
        } else {
            parse_optional_mailboxes(&source.headers.get_all_headers("To"), "To")?
        };
        for mailbox in primary.into_iter().chain(source_to) {
            let key = address_key(&mailbox);
            if key != sender_key && seen_to.insert(key) {
                to.push(mailbox);
            }
        }
    } else {
        for mailbox in explicit_to {
            if seen_to.insert(address_key(&mailbox)) {
                to.push(mailbox);
            }
        }
    }

    let cc = if !explicit_cc.is_empty() {
        dedup_mailboxes(explicit_cc)
    } else if sender_only {
        Vec::new()
    } else {
        let source_cc = parse_optional_mailboxes(&source.headers.get_all_headers("Cc"), "Cc")?;
        let mut cc = Vec::new();
        let mut seen_cc = HashSet::new();
        for mailbox in source_cc {
            let key = address_key(&mailbox);
            if key != sender_key && !seen_to.contains(&key) && seen_cc.insert(key) {
                cc.push(mailbox);
            }
        }
        cc
    };

    if to.is_empty() && cc.is_empty() {
        bail!("Reply has no recipient after excluding the sender");
    }

    let source_subject = first_validated_value(source, "Subject")?.unwrap_or_default();
    let subject = normalize_reply_subject(&source_subject);
    let parent_id = parse_single_message_id(source, "Message-ID")?;
    let source_references = parse_message_id_list(source, "References")?;
    let source_in_reply_to = parse_message_id_list(source, "In-Reply-To")?;
    let in_reply_to = parent_id.as_ref().map(|id| format!("<{id}>"));

    let mut references = source_references.or(source_in_reply_to).unwrap_or_default();
    if let Some(parent_id) = &parent_id {
        if !references.iter().any(|id| id == parent_id) {
            references.push(parent_id.clone());
        }
    }
    let references = (!references.is_empty()).then(|| format_message_ids(&references));

    let attribution_sender = from
        .first()
        .expect("required origin parsing returned a nonempty list");
    let date = first_validated_value(source, "Date")?;
    let attribution = match date {
        Some(date) if !date.trim().is_empty() => {
            format!("On {}, {} wrote:", date.trim(), attribution_sender)
        }
        _ => format!("{attribution_sender} wrote:"),
    };
    validate_header_text(&attribution, "reply attribution")?;

    let quoted_text = if quote_original {
        decoded_text_body(source).context("Failed to prepare quoted source body")?
    } else {
        None
    };

    Ok(ReplyContext {
        to,
        cc,
        subject,
        in_reply_to,
        references,
        attribution,
        quoted_text,
    })
}

fn parse_required_mailboxes(headers: &[&MailHeader<'_>], field: &str) -> Result<Vec<Mailbox>> {
    if headers.is_empty() {
        bail!("Reply source is missing {field}");
    }
    let mailboxes = parse_mailbox_headers(headers, field)?;
    if mailboxes.is_empty() {
        bail!("Reply source {field} has no mailbox");
    }
    Ok(mailboxes)
}

fn parse_optional_mailboxes(headers: &[&MailHeader<'_>], field: &str) -> Result<Vec<Mailbox>> {
    parse_mailbox_headers(headers, field)
}

fn parse_mailbox_headers(headers: &[&MailHeader<'_>], field: &str) -> Result<Vec<Mailbox>> {
    let mut mailboxes = Vec::new();
    for header in headers {
        let decoded = header.get_value();
        validate_header_text(&decoded, &format!("source {field}"))?;
        let addresses = addrparse_header(header)
            .with_context(|| format!("Invalid source {field} address header"))?;
        for address in addresses.iter() {
            match address {
                MailAddr::Single(single) => {
                    mailboxes.push(single_to_mailbox(single, field)?);
                }
                MailAddr::Group(group) => {
                    validate_header_text(&group.group_name, &format!("source {field} group"))?;
                    for single in &group.addrs {
                        mailboxes.push(single_to_mailbox(single, field)?);
                    }
                }
            }
        }
    }
    Ok(mailboxes)
}

fn single_to_mailbox(single: &mailparse::SingleInfo, field: &str) -> Result<Mailbox> {
    if let Some(name) = &single.display_name {
        validate_header_text(name, &format!("source {field} display name"))?;
    }
    validate_header_text(&single.addr, &format!("source {field} address"))?;
    let address = single
        .addr
        .parse()
        .with_context(|| format!("Invalid source {field} mailbox"))?;
    let mailbox = Mailbox::new(single.display_name.clone(), address);
    validate_mailbox(&mailbox, &format!("source {field}"))?;
    Ok(mailbox)
}

fn first_validated_value(source: &ParsedMail<'_>, field: &str) -> Result<Option<String>> {
    match source.headers.get_first_value(field) {
        Some(value) => {
            validate_header_text(&value, &format!("source {field}"))?;
            Ok(Some(value))
        }
        None => Ok(None),
    }
}

fn parse_single_message_id(source: &ParsedMail<'_>, field: &str) -> Result<Option<String>> {
    Ok(parse_message_id_list(source, field)?.and_then(|ids| {
        if ids.len() == 1 {
            ids.into_iter().next()
        } else {
            None
        }
    }))
}

fn parse_message_id_list(source: &ParsedMail<'_>, field: &str) -> Result<Option<Vec<String>>> {
    let values = source.headers.get_all_values(field);
    if values.is_empty() {
        return Ok(None);
    }

    let mut parsed = Vec::new();
    for value in values {
        validate_header_text(&value, &format!("source {field}"))?;
        let Some(ids) = parse_message_ids_with_comments(&value) else {
            return Ok(None);
        };
        if ids.is_empty() || ids.iter().any(|id| !is_valid_message_id(id)) {
            return Ok(None);
        }
        parsed.extend(ids.iter().cloned());
    }
    Ok(Some(parsed))
}

fn parse_message_ids_with_comments(value: &str) -> Option<Vec<String>> {
    let mut cleaned = String::with_capacity(value.len());
    let mut chars = value.chars();
    let mut in_id = false;
    while let Some(character) = chars.next() {
        match character {
            '<' if !in_id => {
                in_id = true;
                cleaned.push(character);
            }
            '>' if in_id => {
                in_id = false;
                cleaned.push(character);
            }
            '(' if !in_id => {
                let mut depth = 1;
                while let Some(character) = chars.next() {
                    match character {
                        '\\' => {
                            chars.next()?;
                        }
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if depth != 0 {
                    return None;
                }
                cleaned.push(' ');
            }
            ')' if !in_id => return None,
            _ => cleaned.push(character),
        }
    }
    mailparse::msgidparse(&cleaned).ok().map(|ids| ids.to_vec())
}

fn is_valid_message_id(id: &str) -> bool {
    if !id.is_ascii() || id.bytes().any(|byte| byte.is_ascii_control()) {
        return false;
    }
    let Some((left, right)) = id.rsplit_once('@') else {
        return false;
    };
    if left.is_empty() || right.is_empty() {
        return false;
    }

    (is_dot_atom(left) || is_no_fold_quote(left))
        && (is_dot_atom(right)
            || (right.starts_with('[')
                && right.ends_with(']')
                && right.len() > 2
                && right[1..right.len() - 1]
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'[' | b']' | b'\\'))))
}

fn is_no_fold_quote(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return false;
    };
    let mut escaped = false;
    for byte in inner.bytes() {
        if escaped {
            if !(b' '..=b'~').contains(&byte) {
                return false;
            }
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e) {
            continue;
        } else {
            return false;
        }
    }
    !escaped
}

fn is_dot_atom(value: &str) -> bool {
    !value.starts_with('.')
        && !value.ends_with('.')
        && !value.contains("..")
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'/'
                        | b'='
                        | b'?'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'{'
                        | b'|'
                        | b'}'
                        | b'~'
                )
        })
}

fn format_message_ids(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("<{id}>"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_reply_subject(subject: &str) -> String {
    let mut remainder = subject.trim();
    while let Some(prefix) = remainder.get(..3) {
        if prefix.eq_ignore_ascii_case("re:") {
            remainder = remainder[3..].trim_start();
        } else {
            break;
        }
    }

    if remainder.is_empty() {
        "Re:".to_string()
    } else {
        format!("Re: {remainder}")
    }
}

fn compose_reply_body(
    body: &str,
    format: BodyFormat,
    quote: Option<(&str, Option<&str>)>,
) -> String {
    let Some((attribution, quoted_text)) = quote else {
        return body.to_string();
    };

    let quote = match format {
        BodyFormat::Plain => {
            let quoted = quoted_text
                .filter(|text| !text.is_empty())
                .map(quote_plain_text);
            match quoted {
                Some(quoted) => format!("{attribution}\n{quoted}"),
                None => attribution.to_string(),
            }
        }
        BodyFormat::Html => {
            let attribution = escape_html(attribution);
            let quoted = quoted_text
                .filter(|text| !text.is_empty())
                .map(escape_html_with_breaks)
                .unwrap_or_default();
            if quoted.is_empty() {
                format!(r#"<blockquote type="cite">{attribution}</blockquote>"#)
            } else {
                format!(
                    r#"<blockquote type="cite"><div>{attribution}</div><div>{quoted}</div></blockquote>"#
                )
            }
        }
    };

    if body.is_empty() {
        quote
    } else {
        match format {
            BodyFormat::Plain => format!("{body}\n\n{quote}"),
            BodyFormat::Html => format!("{body}<br><br>{quote}"),
        }
    }
}

fn quote_plain_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_html_with_breaks(text: &str) -> String {
    escape_html(&text.replace("\r\n", "\n").replace('\r', "\n")).replace('\n', "<br>\n")
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn validate_mailboxes(mailboxes: &[Mailbox], field: &str) -> Result<()> {
    for mailbox in mailboxes {
        validate_mailbox(mailbox, field)?;
    }
    Ok(())
}

fn dedup_mailboxes(mailboxes: Vec<Mailbox>) -> Vec<Mailbox> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for mailbox in mailboxes {
        if seen.insert(address_key(&mailbox)) {
            deduped.push(mailbox);
        }
    }
    deduped
}

fn address_key(mailbox: &Mailbox) -> String {
    mailbox.email.to_string().to_ascii_lowercase()
}

fn validate_mailbox(mailbox: &Mailbox, field: &str) -> Result<()> {
    if let Some(name) = &mailbox.name {
        validate_header_text(name, &format!("{field} display name"))?;
    }
    validate_header_text(mailbox.email.as_ref(), &format!("{field} address"))
}

fn validate_header_text(value: &str, field: &str) -> Result<()> {
    if value
        .chars()
        .any(|character| character.is_control() && character != '\t')
    {
        bail!("{field} contains a disallowed header control character");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox(value: &str) -> Mailbox {
        parse_mailbox(value, "test").unwrap()
    }

    fn new_input() -> NewDraftInput {
        NewDraftInput {
            sender: mailbox("Alice <alice@example.com>"),
            to: vec![mailbox("Bob <bob@example.com>")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Hello".to_string(),
            body: "Body".to_string(),
            format: BodyFormat::Plain,
        }
    }

    fn attachment(filename: &str, content_type: &str, bytes: &[u8]) -> DraftAttachment {
        DraftAttachment {
            filename: filename.to_string(),
            content_type: header::ContentType::parse(content_type).unwrap(),
            bytes: bytes.to_vec(),
        }
    }

    fn compose_reply(
        source: &[u8],
        format: BodyFormat,
        quote_original: bool,
    ) -> Result<ComposedDraft> {
        compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source,
            body: match format {
                BodyFormat::Plain => "New reply".to_string(),
                BodyFormat::Html => "<p>New reply</p>".to_string(),
            },
            format,
            quote_original,
            sender_only: false,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
        })
    }

    fn header_value(parsed: &ParsedMail<'_>, name: &str) -> Option<String> {
        parsed.headers.get_first_value(name)
    }

    #[test]
    fn new_draft_keeps_bcc_and_generates_identity_headers() {
        let composed = compose_new_draft(NewDraftInput {
            sender: parse_mailbox("Alice <alice@example.com>", "sender").unwrap(),
            to: vec![
                parse_mailbox("Bób <bob@example.com>", "To").unwrap(),
                parse_mailbox("Carol <carol@example.com>", "To").unwrap(),
            ],
            cc: vec![parse_mailbox("Dora <dora@example.com>", "Cc").unwrap()],
            bcc: vec![parse_mailbox("Secret <secret@example.com>", "Bcc").unwrap()],
            subject: "Héllo 世界".to_string(),
            body: "Plain body".to_string(),
            format: BodyFormat::Plain,
        })
        .unwrap();

        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert!(parsed
            .headers
            .iter()
            .any(|header| header.get_key().eq_ignore_ascii_case("Bcc")));
        assert!(parsed
            .headers
            .iter()
            .any(|header| header.get_key().eq_ignore_ascii_case("Date")));
        assert_eq!(
            parsed
                .headers
                .iter()
                .find(|header| header.get_key().eq_ignore_ascii_case("Message-ID"))
                .unwrap()
                .get_value(),
            composed.message_id
        );
        assert_eq!(parsed.ctype.mimetype, "text/plain");
        assert_eq!(
            header_value(&parsed, "Subject").as_deref(),
            Some("Héllo 世界")
        );
        assert_eq!(composed.to.len(), 2);
        assert_eq!(composed.cc.len(), 1);
        assert_eq!(composed.bcc.len(), 1);
    }

    #[test]
    fn new_draft_supports_empty_subject_and_body() {
        let mut input = new_input();
        input.subject = String::new();
        input.body = String::new();

        let composed = compose_new_draft(input).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(header_value(&parsed, "Subject"), Some(String::new()));
        assert!(parsed.get_body().unwrap().trim().is_empty());
        assert_eq!(parsed.ctype.mimetype, "text/plain");
        assert_eq!(parsed.ctype.params.get("charset").unwrap(), "utf-8");
    }

    #[test]
    fn new_draft_html_is_a_utf8_single_part() {
        let mut input = new_input();
        input.format = BodyFormat::Html;
        input.body = "<p>Héllo</p>".to_string();

        let composed = compose_new_draft(input).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(parsed.ctype.mimetype, "text/html");
        assert_eq!(parsed.ctype.params.get("charset").unwrap(), "utf-8");
        assert_eq!(parsed.get_body().unwrap().trim_end(), "<p>Héllo</p>");
        assert!(header_value(&parsed, "Content-Transfer-Encoding").is_some());
    }

    #[test]
    fn new_draft_attachments_are_body_first_ordered_and_byte_exact() {
        let binary = [0_u8, 255, 17, 128, b'\r', b'\n'];
        let mut input = new_input();
        input.body = "Body before attachments".to_string();
        let attachments = vec![
            attachment("résumé.pdf", "application/pdf", b"first\xff"),
            attachment("duplicate.bin", "application/octet-stream", &binary),
            attachment("duplicate.bin", "application/octet-stream", b"third\x80"),
        ];

        let composed = compose_new_draft_with_attachments(input, attachments).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(parsed.ctype.mimetype, "multipart/mixed");
        assert_eq!(parsed.subparts.len(), 4);
        assert_eq!(parsed.subparts[0].ctype.mimetype, "text/plain");
        assert_eq!(
            parsed.subparts[0].get_body().unwrap().trim_end(),
            "Body before attachments"
        );

        let expected = [
            ("résumé.pdf", "application/pdf", b"first\xff".as_slice()),
            (
                "duplicate.bin",
                "application/octet-stream",
                binary.as_slice(),
            ),
            (
                "duplicate.bin",
                "application/octet-stream",
                b"third\x80".as_slice(),
            ),
        ];
        for (part, (filename, content_type, bytes)) in parsed.subparts[1..].iter().zip(expected) {
            let disposition = part.get_content_disposition();
            assert_eq!(
                disposition.disposition,
                mailparse::DispositionType::Attachment
            );
            assert_eq!(
                disposition.params.get("filename").map(String::as_str),
                Some(filename)
            );
            assert_eq!(part.ctype.mimetype, content_type);
            assert_eq!(
                header_value(part, "Content-Transfer-Encoding").as_deref(),
                Some("base64")
            );
            assert_eq!(part.get_body_raw().unwrap(), bytes);
        }
    }

    #[test]
    fn new_draft_rejects_missing_to_and_caller_header_injection() {
        let mut missing_to = new_input();
        missing_to.to.clear();
        assert!(compose_new_draft(missing_to).is_err());

        let mut subject_injection = new_input();
        subject_injection.subject = "Hello\r\nBcc: attacker@example.com".to_string();
        assert!(compose_new_draft(subject_injection).is_err());

        let injected_sender = Mailbox::new(
            Some("Alice\nBcc: attacker@example.com".to_string()),
            "alice@example.com".parse().unwrap(),
        );
        let mut sender_injection = new_input();
        sender_injection.sender = injected_sender;
        assert!(compose_new_draft(sender_injection).is_err());

        assert!(parse_mailbox("Bob\r\nBcc: attacker@example.com", "To").is_err());
        assert!(parse_mailbox("not-an-address", "To").is_err());
    }

    #[test]
    fn reply_derives_reply_all_and_safe_quote() {
        let source = b"From: Sender <sender@example.com>\r\n\
Reply-To: Reply <reply@example.com>\r\n\
To: Me <me@example.com>, Other <other@example.com>\r\n\
Cc: Other Again <OTHER@example.com>, Team <team@example.com>\r\n\
Date: Thu, 24 Jul 2026 12:00:00 +0200\r\n\
Subject: RE: Re: Topic\r\n\
Message-ID: <parent@example.com>\r\n\
References: <root@example.com>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
<script>alert(1)</script>";

        let composed = compose_reply_draft(ReplyDraftInput {
            sender: parse_mailbox("Me <me@example.com>", "sender").unwrap(),
            source,
            body: "<p>New reply</p>".to_string(),
            format: BodyFormat::Html,
            quote_original: true,
            sender_only: false,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
        })
        .unwrap();

        assert_eq!(composed.subject, "Re: Topic");
        assert_eq!(
            composed
                .to
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["reply@example.com", "other@example.com"]
        );
        assert_eq!(
            composed
                .cc
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["team@example.com"]
        );
        assert!(composed.bcc.is_empty());

        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();
        assert!(body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!body.contains("<script>alert(1)</script>"));
    }

    #[test]
    fn reply_attachment_keeps_headers_quote_and_omits_source_attachments() {
        let source = b"From: Sender <sender@example.com>\r\n\
To: Me <me@example.com>, Other <other@example.com>\r\n\
Subject: Topic\r\n\
Message-ID: <parent@example.com>\r\n\
Content-Type: multipart/mixed; boundary=source\r\n\r\n\
--source\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Original body\r\n\
--source\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=source-secret.bin\r\n\r\n\
SOURCE-ATTACHMENT-BYTES\r\n\
--source--";
        let composed = compose_reply_draft_with_attachments(
            ReplyDraftInput {
                sender: mailbox("Me <me@example.com>"),
                source,
                body: "<p>New reply</p>".to_string(),
                format: BodyFormat::Html,
                quote_original: true,
                sender_only: false,
                to: Vec::new(),
                cc: Vec::new(),
                bcc: Vec::new(),
            },
            vec![attachment(
                "explicit.dat",
                "application/octet-stream",
                &[0, 255, 1],
            )],
        )
        .unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(parsed.ctype.mimetype, "multipart/mixed");
        assert_eq!(parsed.subparts.len(), 2);
        assert_eq!(parsed.subparts[0].ctype.mimetype, "text/html");
        let body = parsed.subparts[0].get_body().unwrap();
        assert!(body.starts_with("<p>New reply</p>"));
        assert!(body.contains("Original body"));
        assert!(!body.contains("SOURCE-ATTACHMENT-BYTES"));
        assert_eq!(
            header_value(&parsed, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            composed
                .to
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["sender@example.com", "other@example.com"]
        );

        let attachment = &parsed.subparts[1];
        let disposition = attachment.get_content_disposition();
        assert_eq!(
            disposition.disposition,
            mailparse::DispositionType::Attachment
        );
        assert_eq!(
            disposition.params.get("filename").map(String::as_str),
            Some("explicit.dat")
        );
        assert_eq!(attachment.get_body_raw().unwrap(), [0, 255, 1]);
        assert!(!String::from_utf8_lossy(&composed.bytes).contains("source-secret.bin"));
    }

    #[test]
    fn reply_routes_to_reply_to_but_attributes_quote_to_from() {
        let source = b"From: Author <author@example.com>\r\n\
Reply-To: Support <support@example.com>\r\n\
Subject: Topic\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Original";

        let composed = compose_reply(source, BodyFormat::Plain, true).unwrap();

        assert_eq!(
            composed
                .to
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["support@example.com"]
        );
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();
        assert!(body.contains("Author <author@example.com> wrote:"));
        assert!(!body.contains("Support <support@example.com> wrote:"));
    }

    #[test]
    fn reply_flattens_groups_and_preserves_recipient_classes() {
        let source = b"From: Sender <sender@example.com>\r\n\
To: Friends: Me <me@example.com>, Other <other@example.com>;\r\n\
Cc: Team: Cc One <cc@example.com>;\r\n\
Subject: Topic\r\n\r\nBody";

        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();

        assert_eq!(
            composed
                .to
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["sender@example.com", "other@example.com"]
        );
        assert_eq!(
            composed
                .cc
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<_>>(),
            ["cc@example.com"]
        );
    }

    #[test]
    fn reply_rejects_malformed_origin_visible_recipient_and_empty_result() {
        let missing_origin = b"To: other@example.com\r\nSubject: Topic\r\n\r\nBody";
        assert!(compose_reply(missing_origin, BodyFormat::Plain, false).is_err());

        let malformed_reply_to = b"From: sender@example.com\r\nReply-To: invalid\r\n\r\nBody";
        assert!(compose_reply(malformed_reply_to, BodyFormat::Plain, false).is_err());

        let malformed_visible = b"From: sender@example.com\r\nTo: invalid\r\n\r\nBody";
        assert!(compose_reply(malformed_visible, BodyFormat::Plain, false).is_err());

        let self_only = b"From: me@example.com\r\nTo: ME@example.com\r\n\r\nBody";
        assert!(compose_reply(self_only, BodyFormat::Plain, false).is_err());
    }

    #[test]
    fn reply_normalizes_subject_and_builds_thread_headers() {
        let source = b"From: sender@example.com\r\n\
Subject:  rE: RE:   Topic\r\n\
Message-ID: <parent@example.com>\r\n\
References: <root@example.com> <middle@example.com>\r\n\r\nBody";

        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(composed.subject, "Re: Topic");
        assert_eq!(
            header_value(&parsed, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<root@example.com> <middle@example.com> <parent@example.com>")
        );
    }

    #[test]
    fn reply_uses_in_reply_to_as_references_fallback() {
        let source = b"From: sender@example.com\r\n\
Message-ID: <parent@example.com>\r\n\
In-Reply-To: <grandparent@example.com>\r\n\r\nBody";

        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<grandparent@example.com> <parent@example.com>")
        );
    }

    #[test]
    fn reply_uses_valid_folded_ids_and_omits_malformed_ids() {
        let folded = b"From: sender@example.com\r\n\
Subject: Topic\r\n\
\tcontinued\r\n\
Message-ID:\r\n\
\t<parent@example.com>\r\n\
References: <root@example.com>\r\n\
\t<middle@example.com>\r\n\r\nBody";
        let composed = compose_reply(folded, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(composed.subject, "Re: Topic continued");
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<root@example.com> <middle@example.com> <parent@example.com>")
        );

        let malformed = b"From: sender@example.com\r\n\
Message-ID: not-a-message-id\r\n\
References: also-bad\r\n\r\nBody";
        let composed = compose_reply(malformed, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(header_value(&parsed, "In-Reply-To"), None);
        assert_eq!(header_value(&parsed, "References"), None);

        let invalid_syntax = b"From: sender@example.com\r\n\
Message-ID: <parent:injected@example.com>\r\n\
References: <root;bad@example.com>\r\n\r\nBody";
        let composed = compose_reply(invalid_syntax, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(header_value(&parsed, "In-Reply-To"), None);
        assert_eq!(header_value(&parsed, "References"), None);
    }

    #[test]
    fn reply_preserves_commented_thread_ids_and_rejects_broken_comments() {
        let source = b"From: sender@example.com\r\n\
Message-ID: (parent (nested \\) note)) <parent@example.com>\r\n\
References: <first@example.com> (escaped \\( note) <second@example.com>\r\n\r\nBody";
        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(
            header_value(&parsed, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<first@example.com> <second@example.com> <parent@example.com>")
        );
        assert!(parse_message_ids_with_comments("<a@example.com> (unterminated").is_none());
        assert!(parse_message_ids_with_comments("<a@example.com> )").is_none());
        assert!(parse_message_ids_with_comments("<a@example.com> garbage").is_none());
        let bad_id = b"From: sender@example.com\r\nMessage-ID: <bad\tid@example.com>\r\n\r\nBody";
        let composed = compose_reply(bad_id, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(header_value(&parsed, "In-Reply-To"), None);
    }

    #[test]
    fn legal_header_tabs_survive_drafting_but_other_controls_fail() {
        let mut input = new_input();
        input.subject = "First\tSecond".to_string();
        input.to = vec![parse_mailbox("\"Alice\tSmith\" <alice@example.com>", "To").unwrap()];
        let composed = compose_new_draft(input).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(
            header_value(&parsed, "Subject").as_deref(),
            Some("First\tSecond")
        );
        assert!(header_value(&parsed, "To")
            .unwrap()
            .contains("Alice\tSmith"));
        for control in ['\0', '\r', '\n'] {
            assert!(validate_header_text(&format!("a{control}b"), "subject").is_err());
        }
    }

    #[test]
    fn reply_quote_contains_every_mixed_text_segment() {
        let source =
            b"From: sender@example.com\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n\
--x\r\nContent-Type: text/plain\r\n\r\nIntroduction\r\n\
--x\r\nContent-Type: text/plain\r\n\r\nFinal instructions\r\n--x--";
        let composed = compose_reply(source, BodyFormat::Plain, true).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();
        assert!(
            body.replace("\r\n", "\n")
                .contains("> Introduction\n>\n> Final instructions"),
            "{body}"
        );
    }

    #[test]
    fn reply_depth_limit_rejects_before_composition() {
        for (depth, accepted) in [(100, true), (101, false)] {
            let mut source = b"From: sender@example.com\r\n".to_vec();
            source.extend_from_slice(&crate::read::nested_multipart_fixture(depth));
            let result = compose_reply(&source, BodyFormat::Plain, true);
            if accepted {
                let composed = result.unwrap();
                assert!(mailparse::parse_mail(&composed.bytes)
                    .unwrap()
                    .get_body()
                    .unwrap()
                    .contains("Deep body"));
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn reply_preserves_available_references_without_parent_id() {
        let source = b"From: sender@example.com\r\n\
References: <root@example.com>\r\n\r\nBody";
        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(header_value(&parsed, "In-Reply-To"), None);
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<root@example.com>")
        );
    }

    #[test]
    fn source_derived_header_controls_are_rejected() {
        let sources: Vec<Vec<u8>> = vec![
            b"From: sender@example.com\r\nSubject: bad\0subject\r\n\r\nBody".to_vec(),
            b"From: \"bad\0name\" <sender@example.com>\r\n\r\nBody".to_vec(),
            b"From: sender@example.com\r\nMessage-ID: <bad\0id@example.com>\r\n\r\nBody".to_vec(),
            b"From: sender@example.com\r\nReferences: <bad\0id@example.com>\r\n\r\nBody".to_vec(),
            b"From: sender@example.com\r\nDate: bad\0date\r\n\r\nBody".to_vec(),
        ];

        for source in sources {
            assert!(compose_reply(&source, BodyFormat::Plain, false).is_err());
        }
    }

    #[test]
    fn html_reply_escapes_all_source_markup_but_keeps_caller_html() {
        let source = b"From: \"Eve </blockquote>\" <eve@example.com>\r\n\
Date: Now <img src=x onerror=alert(1)>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
</blockquote><script>alert(1)</script><img src=x onerror=alert(2)>&lt;script&gt;";

        let composed = compose_reply(source, BodyFormat::Html, true).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();

        assert!(body.starts_with("<p>New reply</p>"));
        assert!(body.contains("&lt;/blockquote&gt;&lt;script&gt;"));
        assert!(body.contains("&lt;img src=x onerror=alert(2)&gt;"));
        assert!(body.contains("&amp;lt;script&amp;gt;"));
        assert!(!body.contains("<script>"));
        assert!(!body.contains("<img src=x"));
    }

    #[test]
    fn html_only_source_markup_never_enters_the_reply_as_markup() {
        let source = b"From: eve@example.com\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Hello</p><script>alert(1)</script><img src=x onerror=alert(2)></blockquote>";

        let composed = compose_reply(source, BodyFormat::Html, true).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();

        assert!(body.contains("Hello"));
        assert!(!body.contains("<script"));
        assert!(!body.contains("<img src=x"));
        assert!(!body.contains("onerror="));
    }

    #[test]
    fn plain_reply_prefixes_each_quoted_line() {
        let source = b"From: sender@example.com\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
First line\r\nSecond line";

        let composed = compose_reply(source, BodyFormat::Plain, true).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();

        assert!(body.contains("\r\n> First line\r\n> Second line"));
    }

    #[test]
    fn no_quote_omits_attribution_and_does_not_decode_source_body() {
        let source = b"From: sender@example.com\r\n\
Content-Type: text/plain\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
%%%invalid%%%";

        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();

        assert_eq!(parsed.get_body().unwrap().trim_end(), "New reply");
        assert!(!parsed.get_body().unwrap().contains("wrote:"));
    }

    #[test]
    fn quote_decode_failure_is_a_pre_composition_error() {
        let source = b"From: sender@example.com\r\n\
Content-Type: text/plain\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
%%%invalid%%%";

        assert!(compose_reply(source, BodyFormat::Plain, true).is_err());
    }

    #[test]
    fn empty_source_body_keeps_attribution_without_payload() {
        let source = b"From: sender@example.com\r\nSubject: Topic\r\n\r\n";
        let composed = compose_reply(source, BodyFormat::Plain, true).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        let body = parsed.get_body().unwrap();

        assert!(body.contains("sender@example.com wrote:"));
        assert!(!body.contains("\n>"));
    }

    #[test]
    fn destination_resolution_honors_precedence_and_special_use() {
        let mailboxes = vec![
            MailboxListing {
                name: "Nested/Entwürfe".to_string(),
                attributes: vec!["\\dRaFtS".to_string(), "\\HasNoChildren".to_string()],
                delimiter: None,
            },
            MailboxListing {
                name: "Disabled".to_string(),
                attributes: vec!["\\DRAFTS".to_string(), "\\NOSELECT".to_string()],
                delimiter: None,
            },
            MailboxListing {
                name: "Configured".to_string(),
                attributes: Vec::new(),
                delimiter: None,
            },
            MailboxListing {
                name: "Command".to_string(),
                attributes: Vec::new(),
                delimiter: None,
            },
        ];

        assert_eq!(
            resolve_destination(Some("Command"), Some("Configured"), &mailboxes).unwrap(),
            "Command"
        );
        assert_eq!(
            resolve_destination(None, Some("Configured"), &mailboxes).unwrap(),
            "Configured"
        );
        assert_eq!(
            resolve_destination(None, None, &mailboxes).unwrap(),
            "Nested/Entwürfe"
        );
        assert!(resolve_destination(Some("Stale"), None, &mailboxes).is_err());
        assert!(resolve_destination(Some("Disabled"), None, &mailboxes).is_err());
    }

    #[test]
    fn destination_resolution_rejects_zero_and_multiple_candidates() {
        assert!(resolve_destination(None, None, &[]).is_err());
        let mailboxes = vec![
            MailboxListing {
                name: "Drafts".to_string(),
                attributes: vec!["\\Drafts".to_string()],
                delimiter: None,
            },
            MailboxListing {
                name: "Other/Drafts".to_string(),
                attributes: vec!["\\drafts".to_string()],
                delimiter: None,
            },
        ];
        assert!(resolve_destination(None, None, &mailboxes).is_err());
    }

    #[test]
    fn exact_source_requires_one_matching_uid_and_body() {
        assert_eq!(
            require_exact_source(
                vec![MessageFetch {
                    uid: Some(42),
                    body: Some(b"message".to_vec()),
                }],
                42
            )
            .unwrap(),
            b"message"
        );
        assert!(require_exact_source(Vec::new(), 42).is_err());
        assert!(require_exact_source(
            vec![
                MessageFetch {
                    uid: Some(42),
                    body: Some(Vec::new()),
                },
                MessageFetch {
                    uid: Some(42),
                    body: Some(Vec::new()),
                },
            ],
            42
        )
        .is_err());
        assert!(require_exact_source(
            vec![MessageFetch {
                uid: Some(41),
                body: Some(Vec::new()),
            }],
            42
        )
        .is_err());
    }

    #[derive(Default)]
    struct FakeSession {
        append: Option<AppendAttempt>,
        append_count: usize,
        search: Vec<u32>,
        headers: std::collections::HashMap<u32, Vec<HeaderFetch>>,
        fail_recovery: bool,
    }

    impl DraftMailboxSession for FakeSession {
        fn list_mailboxes(&mut self) -> Result<Vec<MailboxListing>> {
            Ok(Vec::new())
        }

        fn append_draft(&mut self, _folder: &str, _bytes: &[u8]) -> AppendAttempt {
            self.append_count += 1;
            self.append.take().unwrap()
        }

        fn select_mailbox(&mut self, _folder: &str) -> Result<()> {
            if self.fail_recovery {
                bail!("fake select failure")
            }
            Ok(())
        }

        fn search_message_id(&mut self, _message_id: &str) -> Result<Vec<u32>> {
            Ok(self.search.clone())
        }

        fn fetch_message_id_header(&mut self, uid: u32) -> Result<Vec<HeaderFetch>> {
            Ok(self.headers.remove(&uid).unwrap_or_default())
        }
    }

    fn composed_for_save() -> ComposedDraft {
        let composed = compose_new_draft_with_attachments(
            new_input(),
            vec![attachment(
                "state-machine.bin",
                "application/octet-stream",
                &[0, 255, 1],
            )],
        )
        .unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(parsed.ctype.mimetype, "multipart/mixed");
        composed
    }

    fn header_fetch(uid: u32, message_id: &str) -> HeaderFetch {
        HeaderFetch {
            uid: Some(uid),
            header: Some(format!("Message-ID: {message_id}\r\n\r\n").into_bytes()),
        }
    }

    #[test]
    fn save_uses_appenduid_without_recovery_and_appends_once() {
        let draft = composed_for_save();
        let mut session = FakeSession {
            append: Some(AppendAttempt::Saved { uid: Some(77) }),
            ..FakeSession::default()
        };
        let outcome = save_composed_draft(
            &mut session,
            || bail!("must not reconnect"),
            "Drafts",
            &draft,
        )
        .unwrap();

        assert_eq!(outcome, SaveOutcome::Saved { uid: 77 });
        assert_eq!(session.append_count, 1);
    }

    #[test]
    fn saved_without_uid_requires_one_structurally_exact_header() {
        let draft = composed_for_save();
        let mut session = FakeSession {
            append: Some(AppendAttempt::Saved { uid: None }),
            search: vec![10, 11],
            headers: [
                (
                    10,
                    vec![header_fetch(10, &format!("prefix{}", draft.message_id))],
                ),
                (11, vec![header_fetch(11, &draft.message_id)]),
            ]
            .into_iter()
            .collect(),
            ..FakeSession::default()
        };
        let outcome = save_composed_draft(
            &mut session,
            || bail!("must not reconnect"),
            "Drafts",
            &draft,
        )
        .unwrap();

        assert_eq!(outcome, SaveOutcome::Saved { uid: 11 });
        assert_eq!(session.append_count, 1);
    }

    #[test]
    fn saved_recovery_zero_or_multiple_exact_is_unresolved() {
        let draft = composed_for_save();
        for exact_count in [0, 2] {
            let mut headers = std::collections::HashMap::new();
            for uid in 1..=exact_count {
                headers.insert(uid, vec![header_fetch(uid, &draft.message_id)]);
            }
            let mut session = FakeSession {
                append: Some(AppendAttempt::SavedWithInvalidUidSet),
                search: (1..=exact_count).collect(),
                headers,
                ..FakeSession::default()
            };
            assert_eq!(
                save_composed_draft(
                    &mut session,
                    || bail!("must not reconnect"),
                    "Drafts",
                    &draft
                )
                .unwrap(),
                SaveOutcome::SavedUidUnresolved
            );
            assert_eq!(session.append_count, 1);
        }
    }

    #[test]
    fn indeterminate_reconnects_for_recovery_without_second_append() {
        let draft = composed_for_save();
        let recovered_id = draft.message_id.clone();
        let mut initial = FakeSession {
            append: Some(AppendAttempt::Indeterminate),
            ..FakeSession::default()
        };
        let outcome = save_composed_draft(
            &mut initial,
            move || {
                Ok(Box::new(FakeSession {
                    search: vec![91],
                    headers: [(91, vec![header_fetch(91, &recovered_id)])]
                        .into_iter()
                        .collect(),
                    ..FakeSession::default()
                }))
            },
            "Drafts",
            &draft,
        )
        .unwrap();

        assert_eq!(outcome, SaveOutcome::Saved { uid: 91 });
        assert_eq!(initial.append_count, 1);
    }

    #[test]
    fn indeterminate_without_recovery_is_unknown() {
        let draft = composed_for_save();
        let mut session = FakeSession {
            append: Some(AppendAttempt::Indeterminate),
            ..FakeSession::default()
        };
        assert_eq!(
            save_composed_draft(&mut session, || bail!("reconnect failed"), "Drafts", &draft)
                .unwrap(),
            SaveOutcome::Unknown
        );
        assert_eq!(session.append_count, 1);
    }

    #[test]
    fn pre_literal_and_rejection_fail_without_reconnect_or_retry() {
        let draft = composed_for_save();
        for append in [AppendAttempt::PreLiteralFailure, AppendAttempt::Rejected] {
            let mut session = FakeSession {
                append: Some(append),
                ..FakeSession::default()
            };
            assert!(save_composed_draft(
                &mut session,
                || bail!("must not reconnect"),
                "Drafts",
                &draft
            )
            .is_err());
            assert_eq!(session.append_count, 1);
        }
    }

    #[test]
    fn receipt_is_one_stable_control_free_line() {
        let receipt = DraftReceipt {
            account: "\u{1b}[31mwork\u{1b}[0m".to_string(),
            folder: "Drafts\u{1b}]0;malicious title\u{7}\nInjected".to_string(),
            uid: 42,
            message_id: "<draft@example.com>".to_string(),
            to: vec!["A <a@example.com>\tB".to_string()],
            cc: Vec::new(),
            bcc: vec!["secret@example.com\u{9b}2J".to_string()],
            subject: "Hello\r\nWorld\u{2028}Again".to_string(),
        };
        let rendered = render_receipt(&receipt);

        assert_eq!(
            rendered,
            "Draft saved: Account=work | Folder=Drafts Injected | UID=42 | To=A <a@example.com> B | Cc= | Bcc=secret@example.com | Subject=Hello  World Again"
        );
        assert!(!rendered.chars().any(char::is_control));
        assert_eq!(rendered.lines().count(), 1);
    }

    #[test]
    fn exact_source_and_recover_uid_ignore_unsolicited_headerless_fetches() {
        let fetched = vec![
            MessageFetch {
                uid: Some(42),
                body: None,
            },
            MessageFetch {
                uid: Some(42),
                body: Some(b"source body".to_vec()),
            },
            MessageFetch {
                uid: Some(99),
                body: Some(b"other".to_vec()),
            },
        ];
        assert_eq!(require_exact_source(fetched, 42).unwrap(), b"source body");

        let draft = composed_for_save();
        let mut session = FakeSession {
            append: Some(AppendAttempt::Saved { uid: None }),
            search: vec![11],
            headers: [(
                11,
                vec![
                    HeaderFetch {
                        uid: Some(11),
                        header: None,
                    },
                    HeaderFetch {
                        uid: Some(99),
                        header: Some(b"Message-ID: <wrong@example.com>\r\n\r\n".to_vec()),
                    },
                    header_fetch(11, &draft.message_id),
                ],
            )]
            .into_iter()
            .collect(),
            ..FakeSession::default()
        };
        assert_eq!(
            recover_uid(&mut session, "Drafts", &draft.message_id).unwrap(),
            Some(11)
        );
    }

    #[test]
    fn references_preserve_no_fold_quote_message_ids() {
        let source = b"From: sender@example.com\r\n\
Message-ID: <\"child@id\"@example.com>\r\n\
References: <\"root.1\"@example.com> <\"mid\\@2\"@example.com>\r\n\r\nBody";
        let composed = compose_reply(source, BodyFormat::Plain, false).unwrap();
        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(
            header_value(&parsed, "In-Reply-To").as_deref(),
            Some("<\"child@id\"@example.com>")
        );
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<\"root.1\"@example.com> <\"mid\\@2\"@example.com> <\"child@id\"@example.com>")
        );
    }

    fn emails(mailboxes: &[Mailbox]) -> Vec<String> {
        mailboxes.iter().map(|m| m.email.to_string()).collect()
    }

    #[test]
    fn reply_sender_only_uses_from_or_reply_to_and_drops_other_recipients() {
        let with_from = b"From: Sender <sender@example.com>\r\n\
To: Me <me@example.com>, Other <other@example.com>\r\n\
Cc: Team <team@example.com>\r\n\
Subject: Topic\r\n\
Message-ID: <parent@example.com>\r\n\r\nBody";

        let composed = compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source: with_from,
            body: "Reply".to_string(),
            format: BodyFormat::Plain,
            quote_original: false,
            sender_only: true,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
        })
        .unwrap();
        assert_eq!(emails(&composed.to), ["sender@example.com"]);
        assert!(composed.cc.is_empty());
        assert!(composed.bcc.is_empty());

        let with_reply_to = b"From: Sender <sender@example.com>\r\n\
Reply-To: Support <support@example.com>\r\n\
To: Me <me@example.com>, Other <other@example.com>\r\n\
Cc: Team <team@example.com>\r\n\
Subject: Topic\r\n\r\nBody";

        let composed = compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source: with_reply_to,
            body: "Reply".to_string(),
            format: BodyFormat::Plain,
            quote_original: false,
            sender_only: true,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
        })
        .unwrap();
        assert_eq!(emails(&composed.to), ["support@example.com"]);
        assert!(composed.cc.is_empty());
    }

    #[test]
    fn reply_explicit_overrides_replace_recipients_and_compose_with_sender_only() {
        let source = b"From: Sender <sender@example.com>\r\n\
To: Me <me@example.com>, Other <other@example.com>\r\n\
Cc: Team <team@example.com>, Extra <extra@example.com>\r\n\
Subject: Topic\r\n\
Message-ID: <parent@example.com>\r\n\
References: <root@example.com>\r\n\r\nBody";

        // Explicit --to replaces derived To, keeps sender verbatim, deduplicates by address_key,
        // and derived Cc excludes addresses present in final To.
        let composed = compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source,
            body: "Reply".to_string(),
            format: BodyFormat::Plain,
            quote_original: false,
            sender_only: false,
            to: vec![
                mailbox("Team Override <team@example.com>"),
                mailbox("TEAM@example.com"),
                mailbox("Me <me@example.com>"),
            ],
            cc: Vec::new(),
            bcc: Vec::new(),
        })
        .unwrap();
        assert_eq!(
            composed
                .to
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["Team Override <team@example.com>", "Me <me@example.com>"]
        );
        assert_eq!(emails(&composed.cc), ["extra@example.com"]);

        // --sender-only composes with explicit --cc and --bcc (including self-BCC).
        let composed = compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source,
            body: "Reply".to_string(),
            format: BodyFormat::Plain,
            quote_original: false,
            sender_only: true,
            to: Vec::new(),
            cc: vec![
                mailbox("Manager <mgr@example.com>"),
                mailbox("MGR@example.com"),
                mailbox("Me <me@example.com>"),
            ],
            bcc: vec![
                mailbox("Me <me@example.com>"),
                mailbox("ME@example.com"),
                mailbox("archive@example.com"),
            ],
        })
        .unwrap();
        assert_eq!(emails(&composed.to), ["sender@example.com"]);
        assert_eq!(
            composed
                .cc
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["Manager <mgr@example.com>", "Me <me@example.com>"]
        );
        assert_eq!(
            composed
                .bcc
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["Me <me@example.com>", "archive@example.com"]
        );

        let parsed = mailparse::parse_mail(&composed.bytes).unwrap();
        assert_eq!(
            header_value(&parsed, "Bcc").as_deref(),
            Some("Me <me@example.com>, archive@example.com")
        );
        assert_eq!(
            header_value(&parsed, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            header_value(&parsed, "References").as_deref(),
            Some("<root@example.com> <parent@example.com>")
        );
    }

    #[test]
    fn reply_sender_only_on_self_authored_message_fails_even_with_other_to_or_bcc() {
        let self_authored = b"From: Me <me@example.com>\r\n\
To: Alice <alice@example.com>\r\n\
Cc: Bob <bob@example.com>\r\n\
Subject: Sent note\r\n\r\nBody";

        // Default reply-all still reaches Alice and Bob.
        let default_reply = compose_reply(self_authored, BodyFormat::Plain, false).unwrap();
        assert_eq!(emails(&default_reply.to), ["alice@example.com"]);
        assert_eq!(emails(&default_reply.cc), ["bob@example.com"]);

        // --sender-only excludes self and omits To/Cc, leaving no visible recipients.
        let err = compose_reply_draft(ReplyDraftInput {
            sender: mailbox("Me <me@example.com>"),
            source: self_authored,
            body: "Reply".to_string(),
            format: BodyFormat::Plain,
            quote_original: false,
            sender_only: true,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: vec![mailbox("me@example.com")],
        })
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Reply has no recipient after excluding the sender"));
    }
}
