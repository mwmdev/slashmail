use anyhow::{bail, Context, Result};
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;

use crate::connection::{ImapSession, VerifiedReadMailbox};
use crate::display::{
    sanitize_folder_name, sanitize_terminal_field, MessageRow, ARRIVAL_SLACK_SECS,
};
pub use crate::model::{
    imap_quote, same_mailbox, validate_folder_name, LONG_LITERAL_UNSUPPORTED,
    NON_ASCII_SEARCH_UNSUPPORTED,
};
use crate::model::{
    sanitize_imap_text as sanitize, validate_query_literals, FetchedHeader, ListedMailbox,
    MailboxListing, SortOutcome,
};

pub struct SearchCriteria {
    pub folder: String,
    pub all_folders: bool,
    pub uids: Vec<u32>,
    pub subject: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub cc: Option<String>,
    pub body: Option<String>,
    pub text: Option<String>,
    pub seen: bool,
    pub unseen: bool,
    pub since: Option<String>,
    pub before: Option<String>,
    pub larger: Option<String>,
    pub smaller: Option<String>,
    pub flagged: bool,
    pub unflagged: bool,
    pub answered: bool,
    pub unanswered: bool,
    pub draft: bool,
    pub message_id: Option<String>,
    pub thread: Option<String>,
    pub limit: Option<usize>,
    /// Order rows by [`MessageRow::sort_time`] on the client instead of with
    /// server SORT, because they will be merged with other accounts' rows by
    /// that key (`--all-accounts`); SORT orders by the uncapped Date header.
    pub client_order: bool,
}

/// Serialize a user search term. ASCII terms become quoted strings; other
/// terms become UTF-8 non-synchronizing literals (RFC 7888), whose length
/// is the byte count of the sanitized text.
fn quote_search_term(value: &str) -> String {
    let clean = sanitize(value);
    if clean.is_ascii() {
        imap_quote(&clean)
    } else {
        format!("{{{}+}}\r\n{clean}", clean.len())
    }
}

/// Reject a built query the connected server cannot receive. Non-ASCII
/// terms are sent as non-synchronizing literals: any size with LITERAL+, at
/// most 4096 bytes with LITERAL-. Without either the search fails here
/// rather than silently matching nothing.
pub fn ensure_query_supported(session: &ImapSession, query: &str) -> Result<()> {
    validate_query_literals(
        session.has_capability("LITERAL+"),
        session.has_capability("LITERAL-"),
        query,
    )
}

const MONTH_ABBRS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// RFC 3501 states servers should accept at least 8000 octets per command line.
// Keep UID set chunks comfortably below that floor.
const MAX_UID_SET_LENGTH: usize = 4000;

fn format_imap_date(day: u32, month: u32, year: i64) -> Result<String> {
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        bail!("Invalid computed date: {year}-{month:02}-{day:02}");
    }
    Ok(format!(
        "{}-{}-{}",
        day,
        MONTH_ABBRS[(month - 1) as usize],
        year
    ))
}

/// Convert seconds since epoch to (year, month, day) using civil calendar math.
fn epoch_to_date(secs: i64) -> (i64, u32, u32) {
    // Algorithm from Howard Hinnant's chrono-Compatible Low-Level Date Algorithms
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Resolve a relative date shorthand (e.g. "7d", "2w", "3m", "1y") to an IMAP date.
fn resolve_relative_date(s: &str) -> Option<Result<String>> {
    let re = Regex::new(r"^(\d+)([dwmy])$").unwrap();
    let caps = re.captures(s)?;
    let n: u32 = match caps[1].parse() {
        Ok(v) => v,
        Err(e) => return Some(Err(e.into())),
    };
    let unit = &caps[2];

    let now_secs = now_epoch_secs();

    Some(match unit {
        "d" | "w" => {
            let days = if unit == "w" { n as i64 * 7 } else { n as i64 };
            let (y, m, d) = epoch_to_date(now_secs - days * 86400);
            format_imap_date(d, m, y)
        }
        "m" => {
            let (year, month, day) = epoch_to_date(now_secs);
            let total_months = (year * 12 + month as i64 - 1) - n as i64;
            let y = total_months.div_euclid(12);
            let m = (total_months.rem_euclid(12) + 1) as u32;
            let d = day.min(days_in_month(y, m));
            format_imap_date(d, m, y)
        }
        "y" => {
            let (year, month, day) = epoch_to_date(now_secs);
            let y = year - n as i64;
            let d = day.min(days_in_month(y, month));
            format_imap_date(d, month, y)
        }
        _ => unreachable!(),
    })
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Parse date into IMAP format (D-Mon-YYYY).
/// Accepts ISO 8601 (YYYY-MM-DD) or relative shorthand (7d, 2w, 3m, 1y).
fn parse_date(s: &str) -> Result<String> {
    if let Some(result) = resolve_relative_date(s) {
        return result;
    }

    let re = Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").unwrap();
    let caps = re.captures(s).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid date '{}' (expected YYYY-MM-DD or relative like 7d, 2w, 3m, 1y)",
            s
        )
    })?;

    let year: i64 = caps[1].parse()?;
    let month: u32 = caps[2].parse()?;
    let day: u32 = caps[3].parse()?;

    format_imap_date(day, month, year).map_err(|_| {
        anyhow::anyhow!(
            "Invalid date '{}' (expected YYYY-MM-DD, e.g. 2025-01-31)",
            s
        )
    })
}

/// Validate and normalize a `--message-id` or `--thread` filter value to `<id>`.
/// Accepts bare (`abc@example.com`) or angle-bracketed (`<abc@example.com>`)
/// IDs, trims outer whitespace, and rejects empty values or values containing
/// whitespace, control characters, or extra angle brackets.
pub fn normalize_message_id_filter(value: &str, flag: &str) -> Result<String> {
    if value.chars().any(char::is_control) {
        bail!(
            "--{flag} must be a valid Message-ID without whitespace, control characters, or extra angle brackets"
        );
    }
    let trimmed = value.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(trimmed);
    if inner.is_empty() {
        bail!("--{flag} must not be empty");
    }
    if inner
        .chars()
        .any(|c| c.is_whitespace() || c == '<' || c == '>')
    {
        bail!(
            "--{flag} must be a valid Message-ID without whitespace, control characters, or extra angle brackets"
        );
    }
    Ok(format!("<{inner}>"))
}

pub fn build_query(criteria: &SearchCriteria) -> Result<String> {
    let mut queries = build_queries(criteria)?;
    if queries.len() > 1 {
        bail!("UID set exceeds single IMAP query length limit; use chunked search");
    }
    Ok(queries.pop().unwrap())
}

/// Build one or more IMAP SEARCH queries for `criteria`. Multiple queries are
/// produced only when `criteria.uids` exceeds `MAX_UID_SET_LENGTH` and must be
/// split into chunks by [`build_uid_set`].
pub fn build_queries(criteria: &SearchCriteria) -> Result<Vec<String>> {
    let mut filter_parts = Vec::new();

    let text_terms = [
        ("SUBJECT", "subject", &criteria.subject),
        ("FROM", "from", &criteria.from),
        ("TO", "to", &criteria.to),
        ("CC", "cc", &criteria.cc),
        ("BODY", "body", &criteria.body),
        ("TEXT", "text", &criteria.text),
    ];
    for (key, flag, value) in text_terms {
        if let Some(value) = value {
            // An empty IMAP substring matches every message, so a filter
            // emptied by an unset variable or stripped controls must not
            // silently widen the selection.
            if sanitize(value).trim().is_empty() {
                bail!("--{flag} must not be empty");
            }
            filter_parts.push(format!("{key} {}", quote_search_term(value)));
        }
    }
    if criteria.seen {
        filter_parts.push("SEEN".to_string());
    }
    if criteria.unseen {
        filter_parts.push("UNSEEN".to_string());
    }
    if let Some(ref since) = criteria.since {
        let date = parse_date(since)?;
        filter_parts.push(format!("SINCE {date}"));
    }
    if let Some(ref before) = criteria.before {
        let date = parse_date(before)?;
        filter_parts.push(format!("BEFORE {date}"));
    }
    if let Some(ref larger) = criteria.larger {
        let bytes = parse_size(larger)?;
        filter_parts.push(format!("LARGER {bytes}"));
    }
    if let Some(ref smaller) = criteria.smaller {
        let bytes = parse_size(smaller)?;
        filter_parts.push(format!("SMALLER {bytes}"));
    }
    if criteria.flagged {
        filter_parts.push("FLAGGED".to_string());
    }
    if criteria.unflagged {
        filter_parts.push("UNFLAGGED".to_string());
    }
    if criteria.answered && criteria.unanswered {
        bail!("Cannot use --answered and --unanswered together");
    }
    if criteria.answered {
        filter_parts.push("ANSWERED".to_string());
    }
    if criteria.unanswered {
        filter_parts.push("UNANSWERED".to_string());
    }
    if criteria.draft {
        filter_parts.push("DRAFT".to_string());
    }
    if let Some(ref message_id) = criteria.message_id {
        let normalized = normalize_message_id_filter(message_id, "message-id")?;
        filter_parts.push(format!(
            "HEADER Message-ID {}",
            quote_search_term(&normalized)
        ));
    }
    if let Some(ref thread) = criteria.thread {
        let normalized = normalize_message_id_filter(thread, "thread")?;
        let term = quote_search_term(&normalized);
        filter_parts.push(format!(
            "(OR HEADER Message-ID {term} (OR HEADER In-Reply-To {term} HEADER References {term}))"
        ));
    }

    if criteria.uids.is_empty() {
        let query = if filter_parts.is_empty() {
            "ALL".to_string()
        } else {
            filter_parts.join(" ")
        };
        return Ok(vec![query]);
    }

    let queries = build_uid_set(&criteria.uids)
        .into_iter()
        .map(|chunk| {
            let mut parts = Vec::with_capacity(1 + filter_parts.len());
            parts.push(format!("UID {chunk}"));
            parts.extend(filter_parts.iter().cloned());
            parts.join(" ")
        })
        .collect();
    Ok(queries)
}

fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        bail!("Invalid size '' (expected bytes, or value with K/M suffix such as 10K or 5M)");
    }

    let (raw, multiplier) = if let Some(n) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        (n.trim(), 1_048_576_u64)
    } else if let Some(n) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        (n.trim(), 1024_u64)
    } else {
        (s, 1_u64)
    };

    let value = raw.parse::<u64>().with_context(|| {
        format!("Invalid size '{s}' (expected bytes, or value with K/M suffix such as 10K or 5M)")
    })?;

    value
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("Size '{s}' is too large"))
}

/// Try UID SORT (REVERSE DATE), returns Ok(Some(ordered_uids)) if server supports SORT,
/// Ok(None) if SORT is unsupported/rejected/unparseable, or Err on transport failure.
fn try_uid_sort(mailbox: &mut VerifiedReadMailbox<'_>, query: &str) -> Result<Option<Vec<u32>>> {
    match mailbox.try_uid_sort(query)? {
        SortOutcome::Sorted(uids) => Ok(Some(uids)),
        SortOutcome::Unsupported => Ok(None),
        SortOutcome::Rejected(reason) => {
            eprintln!(
                "SORT failed, falling back to SEARCH: {}",
                sanitize_terminal_field(&reason)
            );
            Ok(None)
        }
    }
}

/// Number of UIDs in a set built by `build_uid_set` (sorted, deduplicated).
pub fn uid_set_len(set: &str) -> usize {
    set.split(',')
        .map(|part| match part.split_once(':') {
            Some((start, end)) => {
                let start: usize = start.parse().unwrap_or(0);
                let end: usize = end.parse().unwrap_or(0);
                end.saturating_sub(start) + 1
            }
            None => 1,
        })
        .sum()
}

/// Build UID set strings with range compression, chunked to stay under IMAP command length limits.
/// Consecutive UIDs are compressed into `start:end` ranges.
/// Each returned string stays under MAX_UID_SET_LENGTH chars.
pub fn build_uid_set(uids: &[u32]) -> Vec<String> {
    if uids.is_empty() {
        return Vec::new();
    }

    let mut sorted: Vec<u32> = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    // Build ranges
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];
    for &uid in &sorted[1..] {
        if uid == end + 1 {
            end = uid;
        } else {
            ranges.push((start, end));
            start = uid;
            end = uid;
        }
    }
    ranges.push((start, end));

    // Chunk into strings under MAX_UID_SET_LENGTH chars.
    let mut chunks = Vec::new();
    let mut current = String::new();
    for (s, e) in &ranges {
        let part = if s == e {
            format!("{s}")
        } else {
            format!("{s}:{e}")
        };
        if current.is_empty() {
            current = part;
        } else if current.len() + 1 + part.len() > MAX_UID_SET_LENGTH {
            chunks.push(std::mem::take(&mut current));
            current = part;
        } else {
            current.push(',');
            current.push_str(&part);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Rows of one folder matching `query`, newest first, at most `limit`.
/// With `merged` (one folder of `--all-folders`), rows carry their folder.
/// With `server_sort`, the server's SORT order is used when available;
/// otherwise rows are ordered by [`MessageRow::sort_time`], the key results
/// are merged by, so cutting each folder or account to `limit` keeps the
/// overall newest.
#[derive(Clone, Copy)]
struct FetchOptions<'a> {
    allowed_uids: Option<&'a HashSet<u32>>,
    exact_message_id: Option<&'a str>,
    merged: bool,
    server_sort: bool,
    limit: Option<usize>,
}

fn fetch_messages(
    session: &mut ImapSession,
    folder: &ListedMailbox,
    queries: &[String],
    options: FetchOptions<'_>,
) -> Result<Vec<MessageRow>> {
    let FetchOptions {
        allowed_uids,
        exact_message_id,
        merged,
        server_sort,
        limit,
    } = options;
    let mut mailbox = session.examine_listed(folder).with_context(|| {
        format!(
            "Failed to examine folder '{}'",
            sanitize_folder_name(folder)
        )
    })?;
    let rows = RowFetch {
        folder,
        uid_validity: mailbox.opened().uid_validity,
        exact_message_id,
    };

    let mut messages = if queries.len() == 1 {
        let query = &queries[0];
        let sorted = if server_sort {
            try_uid_sort(&mut mailbox, query)?
        } else {
            None
        };
        match sorted {
            // Server SORT order is kept; backfill if vanished messages drop rows below limit.
            Some(uids) => {
                let mut seen = HashSet::with_capacity(uids.len());
                let unique_uids: Vec<u32> = uids
                    .into_iter()
                    .filter(|uid| allowed_uids.is_none_or(|allowed| allowed.contains(uid)))
                    .filter(|uid| seen.insert(*uid))
                    .collect();
                match limit {
                    Some(0) => Vec::new(),
                    Some(n) => {
                        let mut collected = Vec::with_capacity(n.min(unique_uids.len()));
                        let mut offset = 0;
                        while collected.len() < n && offset < unique_uids.len() {
                            let needed = n - collected.len();
                            let end = (offset + needed).min(unique_uids.len());
                            let batch = &unique_uids[offset..end];
                            let mut by_uid = rows.fetch(&mut mailbox, batch)?;
                            collected.extend(batch.iter().filter_map(|uid| by_uid.remove(uid)));
                            offset = end;
                        }
                        collected
                    }
                    None => {
                        let mut by_uid = rows.fetch(&mut mailbox, &unique_uids)?;
                        unique_uids
                            .iter()
                            .filter_map(|uid| by_uid.remove(uid))
                            .collect()
                    }
                }
            }
            None => newest_by_date(&mut mailbox, query, allowed_uids, limit, &rows)?,
        }
    } else if limit == Some(0) {
        Vec::new()
    } else {
        let mut matched = HashSet::new();
        for query in queries {
            matched.extend(
                mailbox
                    .uid_search(query)
                    .context("IMAP SEARCH failed")?
                    .into_iter()
                    .filter(|uid| allowed_uids.is_none_or(|allowed| allowed.contains(uid))),
            );
        }
        let uids: Vec<u32> = matched.into_iter().collect();
        let mut messages: Vec<MessageRow> =
            rows.fetch(&mut mailbox, &uids)?.into_values().collect();
        messages
            .sort_unstable_by_key(|message| std::cmp::Reverse((message.sort_time(), message.uid)));
        if let Some(n) = limit {
            messages.truncate(n);
        }
        messages
    };

    // Gmail lists a message in every label folder; multi-folder results
    // carry its message ID so `search_excluding` can keep one row.
    if merged && !messages.is_empty() && mailbox.has_capability("X-GM-EXT-1") {
        let uids: Vec<u32> = messages.iter().map(|message| message.uid).collect();
        let mut ids = HashMap::new();
        for chunk in &build_uid_set(&uids) {
            ids.extend(
                mailbox
                    .gmail_message_ids(chunk)
                    .context("IMAP FETCH X-GM-MSGID failed")?,
            );
        }
        for message in &mut messages {
            message.gmail_msgid = ids.get(&message.uid).copied();
        }
    }
    Ok(messages)
}

/// Below this many matches, fetching every header is cheaper than extra
/// SEARCH round trips.
const NARROW_ABOVE: usize = 500;
/// Recent windows tried, in days, before fetching every match.
const RECENT_WINDOW_DAYS: [i64; 3] = [7, 31, 366];
const DAY_SECS: i64 = 86_400;

/// Without SORT: matching rows, newest first by [`MessageRow::sort_time`]
/// (ties: newest UID first), truncated to `limit`. Headers cost time per
/// message (about 1 ms each on Gmail), so with a limit and many matches the
/// search is first narrowed with SINCE to recent windows (SINCE uses the
/// arrival date, which servers index; SENTSINCE parses every Date header
/// and took 15 s on a 147,000-message Proton Bridge folder). A message
/// outside a window starting on day `d` arrived before `d` + 1 day (its
/// zone shifts the day by less than one) and sorts at most
/// [`ARRIVAL_SLACK_SECS`] after arriving. Once `limit` rows sort at or after
/// `d` + 1 day + that slack, they are the newest.
fn newest_by_date(
    mailbox: &mut VerifiedReadMailbox<'_>,
    query: &str,
    allowed_uids: Option<&HashSet<u32>>,
    limit: Option<usize>,
    rows: &RowFetch,
) -> Result<Vec<MessageRow>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let uids: Vec<u32> = mailbox
        .uid_search(query)
        .context("IMAP SEARCH failed")?
        .into_iter()
        .filter(|uid| allowed_uids.is_none_or(|allowed| allowed.contains(uid)))
        .collect();
    let mut fetched = HashMap::new();
    let mut fetched_uids = HashSet::new();

    if let Some(n) = limit.filter(|&n| uids.len() > n.max(NARROW_ABOVE)) {
        let now = now_epoch_secs();
        for days in RECENT_WINDOW_DAYS {
            let day_start = (now - days * DAY_SECS).div_euclid(DAY_SECS) * DAY_SECS;
            let (year, month, day) = epoch_to_date(day_start);
            let window: HashSet<u32> = mailbox
                .uid_search(&format!(
                    "{query} SINCE {}",
                    format_imap_date(day, month, year)?
                ))
                .context("IMAP SEARCH failed")?
                .into_iter()
                .filter(|uid| allowed_uids.is_none_or(|allowed| allowed.contains(uid)))
                .collect();
            if window.len() < n {
                continue;
            }
            let missing: Vec<u32> = window
                .iter()
                .copied()
                .filter(|uid| !fetched_uids.contains(uid))
                .collect();
            fetched_uids.extend(missing.iter().copied());
            fetched.extend(rows.fetch(mailbox, &missing)?);
            let mut newest: Vec<(i64, u32)> = window
                .iter()
                .filter_map(|uid| fetched.get(uid).map(|row| (row.sort_time(), *uid)))
                .collect();
            newest.sort_unstable_by(|a, b| b.cmp(a));
            if newest
                .get(n - 1)
                .is_some_and(|(time, _)| *time >= day_start + DAY_SECS + ARRIVAL_SLACK_SECS)
            {
                return Ok(newest[..n]
                    .iter()
                    .filter_map(|(_, uid)| fetched.remove(uid))
                    .collect());
            }
        }
    }

    let missing: Vec<u32> = uids
        .into_iter()
        .filter(|uid| !fetched_uids.contains(uid))
        .collect();
    fetched.extend(rows.fetch(mailbox, &missing)?);
    let mut messages: Vec<MessageRow> = fetched.into_values().collect();
    messages.sort_unstable_by_key(|message| std::cmp::Reverse((message.sort_time(), message.uid)));
    if let Some(n) = limit {
        messages.truncate(n);
    }
    Ok(messages)
}

/// Unfold a raw RFC 5322 header value by removing CRLF/LF before folding
/// whitespace without decoding RFC 2047 encoded words (`=?...?=`).
fn unfold_raw_header_value(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'\n'
            && matches!(bytes[i + 2], b' ' | b'\t')
        {
            i += 2;
            continue;
        }
        if bytes[i] == b'\n' && i + 1 < bytes.len() && matches!(bytes[i + 1], b' ' | b'\t') {
            i += 1;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extract the first parsed angle-bracketed Message-ID from raw header bytes,
/// ignoring comments and quoted strings before any RFC 2047 encoded-word
/// decoding. Mirrors [`RowFetch::row`] semantics.
fn extract_first_message_id(header_bytes: &[u8]) -> Option<String> {
    if let Ok((headers, _)) = mailparse::parse_headers(header_bytes) {
        for h in &headers {
            if h.get_key().eq_ignore_ascii_case("message-id") {
                return message_ids(&unfold_raw_header_value(h.get_value_raw()))
                    .into_iter()
                    .next();
            }
        }
        return None;
    }
    for line in String::from_utf8_lossy(header_bytes).lines() {
        if let Some(v) = line.strip_prefix("Message-ID: ") {
            return message_ids(v).into_iter().next();
        }
    }
    None
}

/// Filter candidate UIDs returned by `HEADER Message-ID` to those whose parsed
/// first `Message-ID` header matches `expected_message_id` exactly
/// (case-sensitive, ignoring header comments). Uses a `Message-ID`-only
/// `BODY.PEEK` fetch via [`VerifiedReadMailbox::fetch_message_id_headers`].
pub fn filter_exact_message_id_uids(
    mailbox: &mut VerifiedReadMailbox<'_>,
    folder: &str,
    uids: &HashSet<u32>,
    expected_message_id: &str,
) -> Result<HashSet<u32>> {
    if uids.is_empty() {
        return Ok(HashSet::new());
    }
    let sorted: Vec<u32> = uids.iter().copied().collect();
    let mut exact = HashSet::new();
    for chunk in &build_uid_set(&sorted) {
        let (headers, had_invalid_uid) = mailbox.fetch_message_id_headers(chunk, uids)?;
        if had_invalid_uid {
            eprintln!(
                "Warning: skipping fetched message(s) with missing/invalid UID in '{}'",
                sanitize_folder_name(folder)
            );
        }
        for (uid, header_bytes) in headers {
            if extract_first_message_id(&header_bytes).as_deref() == Some(expected_message_id) {
                exact.insert(uid);
            }
        }
    }
    Ok(exact)
}

/// Builds header rows for UIDs of the selected mailbox.
struct RowFetch<'a> {
    folder: &'a ListedMailbox,
    uid_validity: Option<u32>,
    exact_message_id: Option<&'a str>,
}

impl RowFetch<'_> {
    /// Rows for `uids`, keyed by UID. Unsolicited FETCH responses (flag
    /// changes made by other clients) are dropped at the connection boundary:
    /// only requested UIDs with header data become rows.
    fn fetch(
        &self,
        mailbox: &mut VerifiedReadMailbox<'_>,
        uids: &[u32],
    ) -> Result<HashMap<u32, MessageRow>> {
        let requested: HashSet<u32> = uids.iter().copied().collect();
        let mut by_uid = HashMap::new();
        for chunk in &build_uid_set(uids) {
            let (headers, had_invalid_uid) = mailbox.fetch_message_headers(chunk, &requested)?;
            if had_invalid_uid {
                eprintln!(
                    "Warning: skipping fetched message(s) with missing/invalid UID in '{}'",
                    sanitize_folder_name(self.folder)
                );
            }
            for header in headers {
                let row = self.row(&header);
                if self
                    .exact_message_id
                    .is_some_and(|expected| row.message_id.as_deref() != Some(expected))
                {
                    continue;
                }
                by_uid.insert(row.uid, row);
            }
        }
        Ok(by_uid)
    }

    fn row(&self, fetch: &FetchedHeader) -> MessageRow {
        let header_bytes = fetch.header_bytes.as_slice();
        let mut subject: Option<String> = None;
        let mut from: Option<String> = None;
        let mut date: Option<String> = None;
        let mut message_id: Option<Option<String>> = None;
        let mut in_reply_to: Option<Vec<String>> = None;
        let mut references: Option<Vec<String>> = None;

        if let Ok((headers, _)) = mailparse::parse_headers(header_bytes) {
            for h in &headers {
                match h.get_key().to_lowercase().as_str() {
                    "subject" if subject.is_none() => subject = Some(h.get_value()),
                    "from" if from.is_none() => from = Some(h.get_value()),
                    "date" if date.is_none() => date = Some(h.get_value()),
                    "message-id" if message_id.is_none() => {
                        message_id = Some(
                            message_ids(&unfold_raw_header_value(h.get_value_raw()))
                                .into_iter()
                                .next(),
                        );
                    }
                    "in-reply-to" if in_reply_to.is_none() => {
                        in_reply_to =
                            Some(message_ids(&unfold_raw_header_value(h.get_value_raw())));
                    }
                    "references" if references.is_none() => {
                        references = Some(message_ids(&unfold_raw_header_value(h.get_value_raw())));
                    }
                    _ => {}
                }
            }
        } else {
            for line in String::from_utf8_lossy(header_bytes).lines() {
                if let Some(v) = line.strip_prefix("Subject: ") {
                    if subject.is_none() {
                        subject = Some(v.to_string());
                    }
                } else if let Some(v) = line.strip_prefix("From: ") {
                    if from.is_none() {
                        from = Some(v.to_string());
                    }
                } else if let Some(v) = line.strip_prefix("Date: ") {
                    if date.is_none() {
                        date = Some(v.to_string());
                    }
                } else if let Some(v) = line.strip_prefix("Message-ID: ") {
                    if message_id.is_none() {
                        message_id = Some(message_ids(v).into_iter().next());
                    }
                } else if let Some(v) = line.strip_prefix("In-Reply-To: ") {
                    if in_reply_to.is_none() {
                        in_reply_to = Some(message_ids(v));
                    }
                } else if let Some(v) = line.strip_prefix("References: ") {
                    if references.is_none() {
                        references = Some(message_ids(v));
                    }
                }
            }
        }

        let subject = subject.unwrap_or_default();
        let from = from.unwrap_or_default();
        let date = date.unwrap_or_default();
        let message_id = message_id.flatten();
        let in_reply_to = in_reply_to.unwrap_or_default();
        let references = references.unwrap_or_default();

        let timestamp = mailparse::dateparse(&date).unwrap_or(0);
        MessageRow {
            account: None,
            uid: fetch.uid,
            folder: Some(self.folder.as_str().to_string()),
            from,
            subject,
            date,
            timestamp,
            size: fetch.size,
            message_id,
            in_reply_to,
            references,
            seen: fetch.seen,
            answered: fetch.answered,
            flagged: fetch.flagged,
            uid_validity: self.uid_validity,
            listed_folder: Some(self.folder.clone()),
            gmail_msgid: None,
            arrival: fetch.arrival,
        }
    }
}

/// Extract every angle-bracketed message ID from a Message-ID, In-Reply-To,
/// or References header value, keeping the brackets. Brackets inside
/// comments `(...)`, quoted strings, or `[...]` domain literals are ignored,
/// as are commas, legacy phrases, and malformed tokens.
pub fn message_ids(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut comment_depth = 0usize;
    let mut in_quote = false;
    let mut in_domain_literal = false;
    let mut escaped = false;
    // Byte offset just after the current '<', and whether the ID so far is valid.
    let mut open: Option<(usize, bool)> = None;

    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && (in_quote || comment_depth > 0 || in_domain_literal) {
            escaped = true;
            continue;
        }
        if comment_depth > 0 {
            match character {
                '(' => comment_depth += 1,
                ')' => comment_depth -= 1,
                _ => {}
            }
            continue;
        }
        if in_domain_literal {
            match character {
                ']' => in_domain_literal = false,
                '[' => {
                    if let Some((_, valid)) = open.as_mut() {
                        *valid = false;
                    }
                }
                c if c.is_whitespace() || c.is_control() => {
                    if let Some((_, valid)) = open.as_mut() {
                        *valid = false;
                    }
                }
                _ => {}
            }
            continue;
        }
        if character == '"' {
            in_quote = !in_quote;
            continue;
        }
        if in_quote {
            if character.is_control() {
                if let Some((_, valid)) = open.as_mut() {
                    *valid = false;
                }
            }
            continue;
        }
        match (character, open.as_mut()) {
            ('<', _) => open = Some((index + 1, true)),
            ('[', Some(_)) => in_domain_literal = true,
            ('>', Some((start, valid))) => {
                let inner = &value[*start..index];
                if *valid && !inner.is_empty() {
                    ids.push(format!("<{inner}>"));
                }
                open = None;
            }
            ('(', Some((_, valid))) => {
                *valid = false;
                comment_depth = 1;
            }
            ('(', None) => comment_depth = 1,
            (c, Some((_, valid))) if c.is_whitespace() || c.is_control() => *valid = false,
            _ => {}
        }
    }
    ids
}

/// Trash, spam, and aggregate mailboxes `--all-folders` never searches:
/// special-use `\All`, `\Trash`, and `\Junk` mailboxes, and well-known
/// names (exact, case-insensitive) for servers without special-use
/// attributes. On Proton Mail Bridge, also the label views: the `Labels`
/// container and `\Flagged` (`Starred`), since every message there also
/// sits in exactly one regular folder.
fn is_excluded_special(mailbox: &MailboxListing, proton_bridge: bool) -> bool {
    if ["\\All", "\\Trash", "\\Junk"]
        .iter()
        .any(|special| mailbox.has_attribute(special))
    {
        return true;
    }
    if proton_bridge
        && (mailbox.name == "Labels"
            || mailbox.name.starts_with("Labels/")
            || mailbox.has_attribute("\\Flagged"))
    {
        return true;
    }
    let lower = mailbox.name.to_lowercase();
    matches!(
        lower.as_str(),
        "all mail"
            | "[gmail]/all mail"
            | "trash"
            | "spam"
            | "junk"
            | "[gmail]/spam"
            | "[gmail]/trash"
    )
}

/// The listed names `--all-folders` searches: selectable mailboxes that are
/// neither excluded special mailboxes nor nested in one (`Trash/Old`).
/// Children of other containers that cannot be opened, such as Gmail's
/// `[Gmail]`, are searched.
fn searchable(folders: &[MailboxListing], proton_bridge: bool) -> Vec<String> {
    let excluded: Vec<&MailboxListing> = folders
        .iter()
        .filter(|mailbox| is_excluded_special(mailbox, proton_bridge))
        .collect();
    let mut selected: Vec<String> = Vec::new();
    for mailbox in folders {
        if mailbox.is_selectable()
            && !is_excluded_special(mailbox, proton_bridge)
            && !excluded.iter().any(|parent| parent.contains(mailbox))
            && !selected
                .iter()
                .any(|seen| same_mailbox(seen, &mailbox.name))
        {
            selected.push(mailbox.name.clone());
        }
    }
    selected
}

fn listed_searchable_mailboxes(
    folders: &[MailboxListing],
    proton_bridge: bool,
) -> Vec<ListedMailbox> {
    let mut mailboxes = Vec::new();
    for name in searchable(folders, proton_bridge) {
        match ListedMailbox::from_listed(name.clone()) {
            Ok(mailbox) => mailboxes.push(mailbox),
            Err(e) => {
                eprintln!(
                    "Warning: skipping folder '{}': {e}",
                    sanitize_folder_name(&name)
                );
            }
        }
    }
    mailboxes
}

/// List every server-listed mailbox included in `--all-folders` operations.
/// Invalid folder names (such as a server returning an empty selectable root)
/// are skipped with a warning so remaining mailboxes still succeed.
pub fn searchable_mailboxes(session: &mut ImapSession) -> Result<Vec<ListedMailbox>> {
    let folders = session.list_all().context("Failed to list folders")?;
    Ok(listed_searchable_mailboxes(
        &folders,
        session.is_proton_bridge(),
    ))
}

/// List every mailbox name included in `--all-folders` operations.
pub fn searchable_folders(session: &mut ImapSession) -> Result<Vec<String>> {
    Ok(searchable_mailboxes(session)?
        .into_iter()
        .map(ListedMailbox::into_inner)
        .collect())
}

/// Search per `criteria`. A single source folder is first resolved to the
/// server's listed name (see [`resolve_folder`]) and `criteria.folder` is
/// updated, so later UID actions use the same mailbox.
pub fn search(session: &mut ImapSession, criteria: &mut SearchCriteria) -> Result<Vec<MessageRow>> {
    search_excluding(session, criteria, None)
}

/// Search for messages to move to `exclude` (a listed name): with
/// `--all-folders` that mailbox is not searched, and naming it as the single
/// source is an error.
pub fn search_excluding(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    exclude: Option<&str>,
) -> Result<Vec<MessageRow>> {
    let queries = build_queries(criteria)?;
    for query in &queries {
        ensure_query_supported(session, query)?;
    }
    let allowed_uids: Option<HashSet<u32>> =
        (!criteria.uids.is_empty()).then(|| criteria.uids.iter().copied().collect());
    let exact_message_id = criteria
        .message_id
        .as_deref()
        .map(|value| normalize_message_id_filter(value, "message-id"))
        .transpose()?;

    if criteria.all_folders {
        // INBOX first: of a Gmail message's label copies the first one found
        // is kept, and the INBOX copy is the natural one to show and act on.
        let mut folder_names = searchable_mailboxes(session)?;
        folder_names.sort_by_key(|name| !same_mailbox(name, "INBOX"));

        // Every folder is cut to `limit` in sort-time order, the same key as
        // the merge below (stable, so folder order breaks ties), so the cut
        // rows include every row of the overall newest `limit`, even after
        // Gmail label duplicates are dropped.
        let mut all_messages = Vec::new();
        for folder in &folder_names {
            if exclude.is_some_and(|excluded| same_mailbox(folder, excluded)) {
                continue;
            }
            match fetch_messages(
                session,
                folder,
                &queries,
                FetchOptions {
                    allowed_uids: allowed_uids.as_ref(),
                    exact_message_id: exact_message_id.as_deref(),
                    merged: true,
                    server_sort: false,
                    limit: criteria.limit,
                },
            ) {
                Ok(msgs) => all_messages.extend(msgs),
                Err(e) => {
                    eprintln!(
                        "Warning: skipping folder '{}': {}",
                        sanitize_folder_name(folder),
                        sanitize_terminal_field(&format!("{e:#}"))
                    );
                }
            }
        }
        let mut all_messages = drop_gmail_label_duplicates(all_messages);
        all_messages.sort_by_key(|message| std::cmp::Reverse(message.sort_time()));
        if let Some(n) = criteria.limit {
            all_messages.truncate(n);
        }
        Ok(all_messages)
    } else {
        let listed = resolve_listed_mailbox(session, &criteria.folder)?;
        criteria.folder = listed.as_str().to_string();
        if exclude.is_some_and(|excluded| same_mailbox(&listed, excluded)) {
            bail!(
                "Source and destination folder are the same ('{}')",
                sanitize_folder_name(&listed)
            );
        }
        fetch_messages(
            session,
            &listed,
            &queries,
            FetchOptions {
                allowed_uids: allowed_uids.as_ref(),
                exact_message_id: exact_message_id.as_deref(),
                merged: false,
                server_sort: !criteria.client_order,
                limit: criteria.limit,
            },
        )
    }
}

/// Verify that every explicitly requested UID was returned by the search.
/// Deduplicates `requested`, lists any missing UIDs in ascending order, and
/// sanitizes `folder` for terminal display.
pub fn ensure_all_uids_present(requested: &[u32], rows: &[MessageRow], folder: &str) -> Result<()> {
    if requested.is_empty() {
        return Ok(());
    }
    let found: HashSet<u32> = rows.iter().map(|row| row.uid).collect();
    let mut missing: Vec<u32> = requested
        .iter()
        .copied()
        .filter(|uid| !found.contains(uid))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "UID(s) {list} not found in '{}'",
            sanitize_folder_name(folder)
        );
    }
    Ok(())
}

/// Gmail lists a message once per label folder. Keep the first row per
/// Gmail message ID (INBOX is searched first). Rows without an ID (other
/// servers) are all kept.
fn drop_gmail_label_duplicates(messages: Vec<MessageRow>) -> Vec<MessageRow> {
    let mut seen = HashSet::new();
    messages
        .into_iter()
        .filter(|message| message.gmail_msgid.is_none_or(|id| seen.insert(id)))
        .collect()
}

/// Match a mailbox strictly by its exact wire name (INBOX case-insensitively),
/// or by stripping a single trailing hierarchy delimiter per RFC 3501 §6.3.3.
/// Never falls back to `utf7::encode`, so already-encoded names like `R&-D`
/// cannot double-encode into `R&--D`.
pub(crate) fn find_created_mailbox<'a>(
    mailboxes: &'a [MailboxListing],
    wire_name: &str,
) -> Option<&'a MailboxListing> {
    if let Some(exact) = mailboxes
        .iter()
        .find(|mailbox| same_mailbox(&mailbox.name, wire_name))
    {
        return Some(exact);
    }
    mailboxes.iter().find(|mailbox| {
        mailbox
            .delimiter
            .as_deref()
            .filter(|delimiter| !delimiter.is_empty())
            .and_then(|delimiter| wire_name.strip_suffix(delimiter))
            .filter(|stripped| !stripped.is_empty())
            .is_some_and(|stripped| same_mailbox(&mailbox.name, stripped))
    })
}

/// Pre-`CREATE` existence check respecting the session's negotiated CREATE
/// encoding: under `UTF8=ACCEPT`, matches only `wire_name` (exact or stripped
/// trailing delimiter) so requesting literal `R&D` never matches `R&-D`; under
/// RFC 3501, also checks raw `requested` when different from `wire_name` so
/// servers listing raw UTF-8 names are still detected without double-encoding.
pub fn lookup_mailbox_for_create(
    session: &mut ImapSession,
    requested: &str,
    wire_name: &str,
) -> Result<Option<MailboxListing>> {
    validate_folder_name(requested)?;
    let folders = session.list_all().context("Failed to list folders")?;
    let found = find_created_mailbox(&folders, wire_name).or_else(|| {
        if !session.utf8_enabled() && requested != wire_name {
            find_created_mailbox(&folders, requested)
        } else {
            None
        }
    });
    Ok(found.cloned())
}

/// Post-`CREATE` verification lookup matching `wire_name` exactly (or with a
/// server-stripped trailing hierarchy delimiter per RFC 3501 §6.3.3), without
/// ever re-running `utf7::encode`.
pub fn lookup_created_mailbox(
    session: &mut ImapSession,
    wire_name: &str,
) -> Result<Option<MailboxListing>> {
    let folders = session.list_all().context("Failed to list folders")?;
    Ok(find_created_mailbox(&folders, wire_name).cloned())
}

/// The server's listed [`MailboxListing`] for a user-supplied folder, or
/// `None` if it is not listed.
pub fn lookup_mailbox(
    session: &mut ImapSession,
    requested: &str,
) -> Result<Option<MailboxListing>> {
    validate_folder_name(requested)?;
    let folders = session.list_all().context("Failed to list folders")?;
    Ok(MailboxListing::find(&folders, requested).cloned())
}

/// The server's listed [`ListedMailbox`] for a user-supplied folder, or `None`
/// if it is not listed.
pub fn lookup_listed_mailbox(
    session: &mut ImapSession,
    requested: &str,
) -> Result<Option<ListedMailbox>> {
    lookup_mailbox(session, requested)?
        .map(|mailbox| mailbox.to_listed_mailbox())
        .transpose()
}

/// Like [`lookup_listed_mailbox`], but a folder that is not listed is an error.
pub fn resolve_listed_mailbox(session: &mut ImapSession, requested: &str) -> Result<ListedMailbox> {
    lookup_listed_mailbox(session, requested)?.ok_or_else(|| missing_folder(requested))
}

/// The server's listed name for a user-supplied folder, or `None` if it is
/// not listed. Accepts the listed name itself or its decoded form
/// ([`MailboxListing::find`]). The LIST pattern is the constant `*` so user
/// input never acts as a wildcard pattern.
pub fn lookup_folder(session: &mut ImapSession, requested: &str) -> Result<Option<String>> {
    Ok(lookup_listed_mailbox(session, requested)?.map(ListedMailbox::into_inner))
}

/// Like [`lookup_folder`], but a folder that is not listed is an error.
pub fn resolve_folder(session: &mut ImapSession, requested: &str) -> Result<String> {
    resolve_listed_mailbox(session, requested).map(ListedMailbox::into_inner)
}

/// The error for a user-supplied folder that is not listed. The name is
/// shown as typed, not decoded.
pub fn missing_folder(requested: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Folder '{}' does not exist. Use `slashmail status` to list available folders.",
        sanitize_terminal_field(requested)
    )
}

/// Group searched rows by their proven server-listed mailbox with the
/// `NonZeroU32` UIDVALIDITY captured at search time. Every row of a group must
/// carry a proven [`ListedMailbox`] (either captured during search or supplied
/// via `default_folder`) and the same nonzero UIDVALIDITY.
pub fn group_message_uids(
    messages: &[MessageRow],
    default_folder: Option<&ListedMailbox>,
) -> Result<BTreeMap<ListedMailbox, (NonZeroU32, Vec<u32>)>> {
    let mut groups: BTreeMap<ListedMailbox, (NonZeroU32, Vec<u32>)> = BTreeMap::new();
    for message in messages {
        let folder = match message.listed_folder.as_ref().or(default_folder) {
            Some(listed) => listed.clone(),
            None => {
                let label = message
                    .folder
                    .as_deref()
                    .map(sanitize_folder_name)
                    .unwrap_or_else(|| "<unknown>".to_string());
                bail!("Missing server-listed mailbox identity for searched mailbox '{label}'");
            }
        };
        let uid_validity = match message.uid_validity.and_then(NonZeroU32::new) {
            Some(value) => value,
            None => bail!(
                "Missing UIDVALIDITY for searched mailbox '{}'",
                sanitize_folder_name(&folder)
            ),
        };
        let folder_label = folder.as_str().to_string();
        let (expected, uids) = groups
            .entry(folder)
            .or_insert_with(|| (uid_validity, Vec::new()));
        if *expected != uid_validity {
            bail!(
                "Searched messages from '{}' have inconsistent UIDVALIDITY",
                sanitize_folder_name(&folder_label)
            );
        }
        uids.push(message.uid);
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_lengths_measure_only_literal_prefixes() {
        let query = format!(
            "SUBJECT {} FROM {} TO {}",
            quote_search_term("a {9999+}"),
            quote_search_term("Zoë {9999+}"),
            quote_search_term("é {5000+}")
        );
        assert_eq!(
            crate::model::literal_lengths(&query).collect::<Vec<_>>(),
            [12, 10]
        );
    }

    #[test]
    fn sanitize_removes_control_chars() {
        assert_eq!(sanitize("hello"), "hello");
        assert_eq!(sanitize("he\nllo"), "hello");
        assert_eq!(sanitize("he\rllo"), "hello");
        assert_eq!(sanitize("he\r\nllo"), "hello");
        assert_eq!(sanitize("he\x00llo"), "hello");
        assert_eq!(sanitize(""), "");
    }

    #[test]
    fn sanitize_preserves_unicode() {
        assert_eq!(sanitize("héllo wörld"), "héllo wörld");
    }

    #[test]
    fn imap_quote_wraps_in_quotes() {
        assert_eq!(imap_quote("hello"), "\"hello\"");
    }

    #[test]
    fn imap_quote_escapes_backslash() {
        assert_eq!(imap_quote("he\\llo"), "\"he\\\\llo\"");
    }

    #[test]
    fn imap_quote_escapes_double_quote() {
        assert_eq!(imap_quote("he\"llo"), "\"he\\\"llo\"");
    }

    #[test]
    fn imap_quote_strips_control_chars() {
        assert_eq!(imap_quote("he\nllo"), "\"hello\"");
    }

    #[test]
    fn parse_date_converts_iso_to_imap() {
        assert_eq!(parse_date("2025-01-01").unwrap(), "1-Jan-2025");
        assert_eq!(parse_date("2025-01-31").unwrap(), "31-Jan-2025");
        assert_eq!(parse_date("2024-12-31").unwrap(), "31-Dec-2024");
        assert_eq!(parse_date("2025-06-15").unwrap(), "15-Jun-2025");
    }

    #[test]
    fn parse_date_rejects_invalid_formats() {
        assert!(parse_date("1-Jan-2025").is_err());
        assert!(parse_date("Jan-1-2025").is_err());
        assert!(parse_date("").is_err());
        assert!(parse_date("2025-13-01").is_err());
        assert!(parse_date("2025-00-01").is_err());
        assert!(parse_date("2025-01-00").is_err());
        assert!(parse_date("2025-01-32").is_err());
    }

    #[test]
    fn parse_date_relative_returns_valid_imap_date() {
        // We can't assert exact dates since they depend on "now",
        // but we can verify the format is valid IMAP date (D-Mon-YYYY)
        let re = Regex::new(r"^\d{1,2}-(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)-\d{4}$")
            .unwrap();
        for input in ["7d", "14d", "2w", "1m", "3m", "6m", "1y", "2y"] {
            let result = parse_date(input).unwrap();
            assert!(
                re.is_match(&result),
                "'{input}' produced invalid IMAP date: '{result}'"
            );
        }
    }

    #[test]
    fn parse_date_relative_zero_days_is_today() {
        // 0d should produce today's date
        let result = parse_date("0d").unwrap();
        // Verify against epoch_to_date(now)
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let (y, m, d) = epoch_to_date(now);
        let expected = format_imap_date(d, m, y).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn epoch_to_date_known_values() {
        // 2025-01-01 00:00:00 UTC = 1735689600
        assert_eq!(epoch_to_date(1_735_689_600), (2025, 1, 1));
        // Unix epoch
        assert_eq!(epoch_to_date(0), (1970, 1, 1));
        // 2000-02-29 (leap year)
        assert_eq!(epoch_to_date(951_782_400), (2000, 2, 29));
    }

    #[test]
    fn days_in_month_leap_year() {
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2023, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29); // century leap
        assert_eq!(days_in_month(1900, 2), 28); // century non-leap
    }

    #[test]
    fn parse_date_relative_month_clamps_day() {
        // If today is Jan 31 and we subtract 1 month, we get Dec 31 (not "Feb 31")
        // We can't control "today" in tests, but we can verify it doesn't error
        assert!(parse_date("1m").is_ok());
        assert!(parse_date("12m").is_ok());
        assert!(parse_date("24m").is_ok());
    }

    #[test]
    fn parse_date_relative_large_values() {
        assert!(parse_date("365d").is_ok());
        assert!(parse_date("52w").is_ok());
        assert!(parse_date("120m").is_ok());
        assert!(parse_date("50y").is_ok());
    }

    #[test]
    fn parse_date_relative_rejects_invalid_unit() {
        assert!(parse_date("7x").is_err());
        assert!(parse_date("3h").is_err());
        assert!(parse_date("d").is_err());
        assert!(parse_date("7").is_err());
    }

    #[test]
    fn parse_size_plain_bytes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("0").unwrap(), 0);
    }

    #[test]
    fn parse_size_kilobytes() {
        assert_eq!(parse_size("1K").unwrap(), 1024);
        assert_eq!(parse_size("1k").unwrap(), 1024);
        assert_eq!(parse_size("10K").unwrap(), 10240);
    }

    #[test]
    fn parse_size_megabytes() {
        assert_eq!(parse_size("1M").unwrap(), 1_048_576);
        assert_eq!(parse_size("1m").unwrap(), 1_048_576);
        assert_eq!(parse_size("5M").unwrap(), 5_242_880);
    }

    #[test]
    fn parse_size_invalid_errors() {
        assert!(parse_size("abc").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn parse_size_overflow_errors() {
        assert!(parse_size("18446744073709551615M").is_err());
    }

    #[test]
    fn build_query_no_criteria_returns_all() {
        let c = default_test_criteria();
        assert_eq!(build_query(&c).unwrap(), "ALL");
    }

    #[test]
    fn build_query_subject_only() {
        let mut c = default_test_criteria();
        c.subject = Some("test".into());
        assert_eq!(build_query(&c).unwrap(), "SUBJECT \"test\"");
    }

    #[test]
    fn build_query_combined_fields() {
        let mut c = default_test_criteria();
        c.subject = Some("invoice".into());
        c.from = Some("user@example.com".into());
        assert_eq!(
            build_query(&c).unwrap(),
            "SUBJECT \"invoice\" FROM \"user@example.com\""
        );
    }

    #[test]
    fn build_query_to_and_cc() {
        let mut c = default_test_criteria();
        c.to = Some("alice@example.com".into());
        c.cc = Some("bob@example.com".into());
        assert_eq!(
            build_query(&c).unwrap(),
            "TO \"alice@example.com\" CC \"bob@example.com\""
        );
    }

    #[test]
    fn build_query_seen() {
        let mut c = default_test_criteria();
        c.seen = true;
        assert_eq!(build_query(&c).unwrap(), "SEEN");
    }

    #[test]
    fn build_query_unseen_with_from() {
        let mut c = default_test_criteria();
        c.from = Some("alice@example.com".into());
        c.unseen = true;
        assert_eq!(
            build_query(&c).unwrap(),
            "FROM \"alice@example.com\" UNSEEN"
        );
    }

    #[test]
    fn build_query_date_range() {
        let mut c = default_test_criteria();
        c.since = Some("2025-01-01".into());
        c.before = Some("2025-12-31".into());
        assert_eq!(
            build_query(&c).unwrap(),
            "SINCE 1-Jan-2025 BEFORE 31-Dec-2025"
        );
    }

    #[test]
    fn build_query_size_filter() {
        let mut c = default_test_criteria();
        c.larger = Some("1M".into());
        assert_eq!(build_query(&c).unwrap(), "LARGER 1048576");
    }

    #[test]
    fn build_query_invalid_date_errors() {
        let mut c = default_test_criteria();
        c.since = Some("not-a-date".into());
        assert!(build_query(&c).is_err());
    }

    #[test]
    fn build_query_invalid_size_errors() {
        let mut c = default_test_criteria();
        c.larger = Some("abc".into());
        assert!(build_query(&c).is_err());
    }

    #[test]
    fn build_uid_set_empty() {
        assert!(build_uid_set(&[]).is_empty());
    }

    #[test]
    fn build_uid_set_single() {
        assert_eq!(build_uid_set(&[42]), vec!["42"]);
    }

    #[test]
    fn build_uid_set_compresses_ranges() {
        assert_eq!(build_uid_set(&[1, 2, 3, 5, 7, 8, 9]), vec!["1:3,5,7:9"]);
    }

    #[test]
    fn build_uid_set_unsorted_input() {
        assert_eq!(build_uid_set(&[5, 3, 1, 2, 4]), vec!["1:5"]);
    }

    #[test]
    fn build_uid_set_deduplicates() {
        assert_eq!(build_uid_set(&[1, 1, 2, 2, 3]), vec!["1:3"]);
    }

    #[test]
    fn build_uid_set_chunks_large_sets() {
        // Generate enough UIDs to exceed MAX_UID_SET_LENGTH chars.
        let uids: Vec<u32> = (0..2000).map(|i| i * 3).collect();
        let chunks = build_uid_set(&uids);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= MAX_UID_SET_LENGTH);
        }
    }

    #[test]
    fn build_query_body_only() {
        let mut c = default_test_criteria();
        c.body = Some("invoice".into());
        assert_eq!(build_query(&c).unwrap(), "BODY \"invoice\"");
    }

    #[test]
    fn build_query_text_only() {
        let mut c = default_test_criteria();
        c.text = Some("meeting".into());
        assert_eq!(build_query(&c).unwrap(), "TEXT \"meeting\"");
    }

    #[test]
    fn build_query_body_with_subject() {
        let mut c = default_test_criteria();
        c.subject = Some("report".into());
        c.body = Some("quarterly".into());
        assert_eq!(
            build_query(&c).unwrap(),
            "SUBJECT \"report\" BODY \"quarterly\""
        );
    }

    #[test]
    fn build_query_uid_narrows_other_filters() {
        let mut c = default_test_criteria();
        c.uids = vec![42];
        assert_eq!(build_query(&c).unwrap(), "UID 42");
        c.subject = Some("report".into());
        assert_eq!(build_query(&c).unwrap(), "UID 42 SUBJECT \"report\"");
    }

    #[test]
    fn build_queries_deduplicates_sorts_and_compresses_uids() {
        let mut c = default_test_criteria();
        c.uids = vec![10, 4, 2, 10, 3, 2];
        assert_eq!(build_query(&c).unwrap(), "UID 2:4,10");
        assert_eq!(build_queries(&c).unwrap(), vec!["UID 2:4,10"]);
    }

    #[test]
    fn build_queries_chunks_large_uid_sets_within_limit() {
        let mut c = default_test_criteria();
        c.uids = (1..=2000).map(|i| i * 3).collect();
        let queries = build_queries(&c).unwrap();
        assert!(queries.len() > 1);
        for query in &queries {
            let set = query.strip_prefix("UID ").unwrap();
            assert!(set.len() <= MAX_UID_SET_LENGTH);
        }
        assert!(build_query(&c).is_err());
    }

    #[test]
    fn ensure_all_uids_present_reports_sorted_deduplicated_missing_uids() {
        let rows = [
            searched_row(Some("INBOX"), 2, Some(10)),
            searched_row(Some("INBOX"), 5, Some(10)),
        ];

        assert!(ensure_all_uids_present(&[], &rows, "INBOX").is_ok());
        assert!(ensure_all_uids_present(&[5, 2, 2], &rows, "INBOX").is_ok());

        let err = ensure_all_uids_present(&[99, 2, 42, 99], &rows, "INBOX")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "UID(s) 42, 99 not found in 'INBOX'");

        let err = ensure_all_uids_present(&[7], &[], "Caf&AOk-")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "UID(s) 7 not found in 'Café'");

        let err = ensure_all_uids_present(&[7], &[], "Bad\x1b[31mName")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "UID(s) 7 not found in 'BadName'");
    }

    #[test]
    fn non_ascii_terms_become_byte_counted_literals() {
        let mut c = default_test_criteria();
        c.subject = Some("café".into());
        assert_eq!(build_query(&c).unwrap(), "SUBJECT {5+}\r\ncafé");

        c.from = Some("Zoë \"Q\"\r\n".into());
        c.to = Some("a\"b\\c".into());
        c.unseen = true;
        assert_eq!(
            build_query(&c).unwrap(),
            "SUBJECT {5+}\r\ncafé FROM {8+}\r\nZoë \"Q\" TO \"a\\\"b\\\\c\" UNSEEN"
        );
    }

    #[test]
    fn folder_names_are_validated_not_rewritten() {
        for valid in ["INBOX", "Projects \"Q1\" *%", "Back\\slash", "Ärger"] {
            assert!(validate_folder_name(valid).is_ok(), "{valid:?}");
        }
        for invalid in ["", "Bad\rName", "Bad\nName", "Bad\0Name", "Bad\u{85}Name"] {
            assert!(validate_folder_name(invalid).is_err(), "{invalid:?}");
        }
    }

    fn searched_row(folder: Option<&str>, uid: u32, uid_validity: Option<u32>) -> MessageRow {
        let listed_folder =
            folder.map(|name| ListedMailbox::from_listed(name.to_string()).unwrap());
        MessageRow {
            account: None,
            uid,
            folder: folder.map(str::to_string),
            from: String::new(),
            subject: String::new(),
            date: String::new(),
            timestamp: 0,
            size: 0,
            message_id: None,
            in_reply_to: Vec::new(),
            references: Vec::new(),
            seen: false,
            answered: false,
            flagged: false,
            uid_validity,
            listed_folder,
            gmail_msgid: None,
            arrival: None,
        }
    }

    #[test]
    fn grouping_binds_uids_to_their_searched_mailbox_identity() {
        let inbox = ListedMailbox::from_listed("INBOX".to_string()).unwrap();
        assert!(group_message_uids(&[], Some(&inbox)).unwrap().is_empty());

        let rows = [
            searched_row(None, 3, Some(10)),
            searched_row(Some("Archive"), 3, Some(20)),
            searched_row(None, 5, Some(10)),
        ];
        let groups = group_message_uids(&rows, Some(&inbox)).unwrap();
        assert_eq!(groups["INBOX"], (NonZeroU32::new(10).unwrap(), vec![3, 5]));
        assert_eq!(groups["Archive"], (NonZeroU32::new(20).unwrap(), vec![3]));

        for identity in [None, Some(0)] {
            let rows = [searched_row(None, 1, identity)];
            let error = group_message_uids(&rows, Some(&inbox)).unwrap_err();
            assert!(error
                .to_string()
                .contains("Missing UIDVALIDITY for searched mailbox"));
        }

        let inconsistent = [
            searched_row(None, 1, Some(10)),
            searched_row(None, 2, Some(11)),
        ];
        assert!(group_message_uids(&inconsistent, Some(&inbox)).is_err());

        // Rows without a proven ListedMailbox cannot forge one via public `folder`.
        let mut forged = searched_row(None, 9, Some(10));
        forged.folder = Some("Unlisted".to_string());
        let err = group_message_uids(&[forged], None).unwrap_err();
        assert!(err
            .to_string()
            .contains("Missing server-listed mailbox identity"));

        // Mutating the public `folder` field does not override the proven `listed_folder`.
        let mut mutated = searched_row(Some("Archive"), 12, Some(20));
        mutated.folder = Some("Tampered".to_string());
        let groups = group_message_uids(&[mutated], None).unwrap();
        assert!(groups.contains_key("Archive"));
        assert!(!groups.contains_key("Tampered"));
    }

    #[test]
    fn listed_searchable_mailboxes_skips_empty_selectable_entries() {
        let folders = vec![
            MailboxListing {
                name: String::new(),
                attributes: vec![],
                delimiter: Some("/".to_string()),
            },
            MailboxListing {
                name: "INBOX".to_string(),
                attributes: vec![],
                delimiter: Some("/".to_string()),
            },
            MailboxListing {
                name: "Archive".to_string(),
                attributes: vec![],
                delimiter: Some("/".to_string()),
            },
        ];
        let listed = listed_searchable_mailboxes(&folders, false);
        let names: Vec<&str> = listed.iter().map(ListedMailbox::as_str).collect();
        assert_eq!(names, vec!["INBOX", "Archive"]);
    }

    #[test]
    fn message_ids_extracts_bracketed_ids_and_skips_noise() {
        assert_eq!(
            message_ids("<root@example.com> <mid@example.com>"),
            ["<root@example.com>", "<mid@example.com>"]
        );
        assert_eq!(
            message_ids("<a@x>,<b@y>  (Alice's message of Monday)"),
            ["<a@x>", "<b@y>"]
        );
        assert_eq!(
            message_ids("junk <broken <real@example.com> <> <sp ace@x> <tail"),
            ["<real@example.com>"]
        );
        assert!(message_ids("not-a-message-id").is_empty());
        assert_eq!(
            message_ids(r#"<id@x> (from "Bob" <bob@example.com>) "Re: <fake@x>" <next@x>"#),
            ["<id@x>", "<next@x>"]
        );
        assert_eq!(
            message_ids(r#"<"john doe"@example.com> (nested (<no@x>) \) ok) <after@x>"#),
            [r#"<"john doe"@example.com>"#, "<after@x>"]
        );
        // Angle brackets inside RFC 5322 domain literals (`[...]`) stay part of the enclosing ID.
        assert_eq!(
            message_ids("<other@[<abc@example.com>]>"),
            ["<other@[<abc@example.com>]>"]
        );
        assert_eq!(
            message_ids(r"<other@[\]<abc@example.com>]> <next@x>"),
            [r"<other@[\]<abc@example.com>]>", "<next@x>"]
        );
        // Double quotes inside RFC 5322 domain literals are ordinary dtext, not quoted-string delimiters.
        assert_eq!(
            message_ids(r#"<other@[a"b]> <next@x>"#),
            [r#"<other@[a"b]>"#, "<next@x>"]
        );
        assert_eq!(
            message_ids(r#"<other@["]> <root@example.com>"#),
            [r#"<other@["]>"#, "<root@example.com>"]
        );
        // Comments inside obsolete RFC 5322 §4.5.4 Message-ID local parts cannot inject a nested ID.
        assert!(message_ids("<other(see <abc@example.com>)@example.org>").is_empty());
        assert_eq!(
            message_ids("<other(see <abc@example.com>)@example.org> <next@x>"),
            ["<next@x>"]
        );
    }

    /// Helper to build a default SearchCriteria with all fields set to None/false.
    fn default_test_criteria() -> SearchCriteria {
        SearchCriteria {
            folder: "INBOX".into(),
            all_folders: false,
            uids: Vec::new(),
            subject: None,
            from: None,
            to: None,
            cc: None,
            body: None,
            text: None,
            seen: false,
            unseen: false,
            since: None,
            before: None,
            larger: None,
            smaller: None,
            flagged: false,
            unflagged: false,
            answered: false,
            unanswered: false,
            draft: false,
            message_id: None,
            thread: None,
            limit: None,
            client_order: false,
        }
    }

    #[test]
    fn build_query_smaller_only() {
        let mut c = default_test_criteria();
        c.smaller = Some("1M".into());
        assert_eq!(build_query(&c).unwrap(), "SMALLER 1048576");
    }

    #[test]
    fn build_query_size_range() {
        let mut c = default_test_criteria();
        c.larger = Some("1K".into());
        c.smaller = Some("1M".into());
        assert_eq!(build_query(&c).unwrap(), "LARGER 1024 SMALLER 1048576");
    }

    #[test]
    fn build_query_flagged() {
        let mut c = default_test_criteria();
        c.flagged = true;
        assert_eq!(build_query(&c).unwrap(), "FLAGGED");
    }

    #[test]
    fn build_query_unflagged() {
        let mut c = default_test_criteria();
        c.unflagged = true;
        assert_eq!(build_query(&c).unwrap(), "UNFLAGGED");
    }

    #[test]
    fn build_query_answered() {
        let mut c = default_test_criteria();
        c.answered = true;
        assert_eq!(build_query(&c).unwrap(), "ANSWERED");
    }

    #[test]
    fn build_query_unanswered_and_conflict() {
        let mut c = default_test_criteria();
        c.unanswered = true;
        assert_eq!(build_query(&c).unwrap(), "UNANSWERED");

        c.answered = true;
        assert_eq!(
            build_query(&c).unwrap_err().to_string(),
            "Cannot use --answered and --unanswered together"
        );
    }

    #[test]
    fn build_query_message_id_normalizes_bare_and_bracketed() {
        for input in [
            "abc@example.com",
            "<abc@example.com>",
            "  abc@example.com  ",
            "  <abc@example.com>  ",
        ] {
            let mut c = default_test_criteria();
            c.message_id = Some(input.into());
            assert_eq!(
                build_query(&c).unwrap(),
                r#"HEADER Message-ID "<abc@example.com>""#,
                "{input:?}"
            );
        }
        // Legacy ID without '@' still round-trips cleanly.
        let mut c = default_test_criteria();
        c.message_id = Some("legacy-id-123".into());
        assert_eq!(
            build_query(&c).unwrap(),
            r#"HEADER Message-ID "<legacy-id-123>""#
        );
    }

    #[test]
    fn build_query_thread_emits_parenthesized_or_header_query() {
        for input in ["root@example.com", "<root@example.com>"] {
            let mut c = default_test_criteria();
            c.thread = Some(input.into());
            assert_eq!(
                build_query(&c).unwrap(),
                r#"(OR HEADER Message-ID "<root@example.com>" (OR HEADER In-Reply-To "<root@example.com>" HEADER References "<root@example.com>"))"#,
                "{input:?}"
            );
        }
    }

    #[test]
    fn build_query_message_id_and_thread_reject_invalid_values() {
        for flag in ["message-id", "thread"] {
            for bad in [
                "",
                "   ",
                "<>",
                "<   >",
                "<unclosed@example.com",
                "unopened@example.com>",
                "<<double@example.com>>",
                "<a b@example.com>",
                "a\tb@example.com",
                "a@b.com\r\n",
                "a\r\nb@c.com",
                "a\0b@c.com",
                "a\u{1b}b@c.com",
            ] {
                let mut c = default_test_criteria();
                if flag == "message-id" {
                    c.message_id = Some(bad.into());
                } else {
                    c.thread = Some(bad.into());
                }
                let err = build_query(&c).unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!("--{flag} ")),
                    "{flag} {bad:?}: {err}"
                );
            }
        }
    }

    #[test]
    fn build_query_non_ascii_message_id_and_thread_use_utf8_literals() {
        let id = "café@example.com";
        let bracketed = format!("<{id}>");
        let literal = format!("{{{}+}}\r\n{bracketed}", bracketed.len());

        let mut c = default_test_criteria();
        c.message_id = Some(id.into());
        let msg_query = build_query(&c).unwrap();
        assert_eq!(msg_query, format!("HEADER Message-ID {literal}"));
        assert!(validate_query_literals(true, false, &msg_query).is_ok());
        assert!(validate_query_literals(false, true, &msg_query).is_ok());
        assert_eq!(
            validate_query_literals(false, false, &msg_query)
                .unwrap_err()
                .to_string(),
            NON_ASCII_SEARCH_UNSUPPORTED
        );

        let mut c = default_test_criteria();
        c.thread = Some(id.into());
        let thread_query = build_query(&c).unwrap();
        assert_eq!(
            thread_query,
            format!("(OR HEADER Message-ID {literal} (OR HEADER In-Reply-To {literal} HEADER References {literal}))")
        );
        assert!(validate_query_literals(true, false, &thread_query).is_ok());
        assert!(validate_query_literals(false, true, &thread_query).is_ok());
        assert_eq!(
            validate_query_literals(false, false, &thread_query)
                .unwrap_err()
                .to_string(),
            NON_ASCII_SEARCH_UNSUPPORTED
        );

        // Over LITERAL- limit (4096 bytes) fails with LITERAL- only, succeeds with LITERAL+.
        let long_id = format!("{}é@example.com", "a".repeat(4100));
        let mut c = default_test_criteria();
        c.thread = Some(long_id);
        let long_query = build_query(&c).unwrap();
        assert!(validate_query_literals(true, false, &long_query).is_ok());
        assert_eq!(
            validate_query_literals(false, true, &long_query)
                .unwrap_err()
                .to_string(),
            LONG_LITERAL_UNSUPPORTED
        );
    }

    #[test]
    fn build_query_thread_combines_with_filters_and_uids() {
        let mut c = default_test_criteria();
        c.uids = vec![10, 11];
        c.unanswered = true;
        c.since = Some("2026-01-15".into());
        c.thread = Some("root@example.com".into());
        assert_eq!(
            build_query(&c).unwrap(),
            r#"UID 10:11 SINCE 15-Jan-2026 UNANSWERED (OR HEADER Message-ID "<root@example.com>" (OR HEADER In-Reply-To "<root@example.com>" HEADER References "<root@example.com>"))"#
        );
    }

    #[test]
    fn build_query_draft() {
        let mut c = default_test_criteria();
        c.draft = true;
        assert_eq!(build_query(&c).unwrap(), "DRAFT");
    }

    #[test]
    fn empty_or_control_only_text_filters_are_rejected() {
        for value in ["", "   ", "\u{1b}", "\t\r\n"] {
            let mut c = default_test_criteria();
            c.from = Some(value.into());
            let error = build_query(&c).unwrap_err();
            assert_eq!(error.to_string(), "--from must not be empty", "{value:?}");
        }
        let mut c = default_test_criteria();
        c.text = Some("\u{0}".into());
        assert_eq!(
            build_query(&c).unwrap_err().to_string(),
            "--text must not be empty"
        );
        c.text = Some(" x ".into());
        assert_eq!(build_query(&c).unwrap(), "TEXT \" x \"");
    }

    #[test]
    fn all_folders_skips_trash_junk_and_aggregates_with_their_children() {
        let listing = |name: &str, attributes: &[&str]| MailboxListing {
            name: name.into(),
            attributes: attributes.iter().map(|a| a.to_string()).collect(),
            delimiter: Some("/".into()),
        };
        let folders = [
            listing("INBOX", &[]),
            listing("Deleted Items", &["\\Trash"]),
            listing("Deleted Items/Old", &[]),
            listing("Deleted Items Archive", &[]),
            listing("Junk Email", &["\\HasNoChildren", "\\junk"]),
            listing("Everything", &["\\All"]),
            listing("[Gmail]", &["\\HasChildren", "\\Noselect"]),
            listing("[Gmail]/Starred", &["\\Flagged"]),
            listing("[Gmail]/Trash", &["\\HasChildren", "\\Trash"]),
            listing("[Gmail]/Trash/MWM", &[]),
            listing("Trash", &[]),
            listing("Trash/2024", &[]),
            listing("Archive", &["\\Archive"]),
            listing("Small mail", &[]),
        ];
        assert_eq!(
            searchable(&folders, false),
            [
                "INBOX",
                "Deleted Items Archive",
                "[Gmail]/Starred",
                "Archive",
                "Small mail"
            ]
        );
    }

    #[test]
    fn mailbox_identity_is_exact_except_inbox() {
        assert!(same_mailbox("inbox", "INBOX"));
        assert!(same_mailbox("Archive", "Archive"));
        assert!(!same_mailbox("archive", "Archive"));
    }

    #[test]
    fn parse_date_validates_calendar_days_and_year_bounds() {
        assert_eq!(parse_date("2024-02-29").unwrap(), "29-Feb-2024");
        assert!(parse_date("2025-02-29").is_err());
        assert!(parse_date("2025-02-30").is_err());
        assert!(parse_date("2025-04-31").is_err());
        assert!(parse_date("0000-01-01").is_err());
        assert!(format_imap_date(1, 1, 0).is_err());
        assert!(format_imap_date(1, 1, 10000).is_err());
    }

    #[test]
    fn epoch_to_date_handles_pre_1970_dates_with_euclid() {
        assert_eq!(epoch_to_date(-1), (1969, 12, 31));
        assert_eq!(epoch_to_date(-86_400), (1969, 12, 31));
        assert_eq!(epoch_to_date(-86_401), (1969, 12, 30));
    }

    #[test]
    fn searchable_deduplicates_and_excludes_proton_labels_without_parent() {
        let listing = |name: &str, attributes: &[&str], delimiter: Option<&str>| MailboxListing {
            name: name.into(),
            attributes: attributes.iter().map(|a| a.to_string()).collect(),
            delimiter: delimiter.map(str::to_string),
        };
        let folders = [
            listing("INBOX", &[], Some("/")),
            listing("inbox", &[], Some("/")),
            listing("Archive", &[], Some("/")),
            listing("Archive", &[], Some("/")),
            listing("Labels/Important", &[], None),
            listing("Starred", &["\\Flagged"], Some("/")),
        ];
        assert_eq!(searchable(&folders, true), ["INBOX", "Archive"]);
    }

    fn scripted_search_session<F>(
        caps: &str,
        handler: F,
    ) -> (ImapSession, std::thread::JoinHandle<()>)
    where
        F: FnOnce(&mut std::io::BufReader<std::net::TcpStream>, &mut std::net::TcpStream)
            + Send
            + 'static,
    {
        use std::io::{BufRead, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let caps = caps.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();

            stream.write_all(b"* OK ready\r\n").unwrap();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            writeln!(stream, "{tag} OK logged in\r").unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            write!(stream, "* CAPABILITY {caps}\r\n{tag} OK caps\r\n").unwrap();

            handler(&mut reader, &mut stream);
        });
        let session = crate::connection::connect("127.0.0.1", port, false, "u", "p").unwrap();
        (session, handle)
    }

    #[test]
    fn single_folder_sort_backfills_vanished_uids_and_sets_folder_and_first_headers() {
        use std::io::{BufRead, Write};

        let (mut session, server) = scripted_search_session("IMAP4rev1 SORT", |reader, stream| {
            let mut read_cmd = || {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let tag = line.split_whitespace().next().unwrap().to_string();
                (tag, line)
            };

            // LIST "" *
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("LIST"));
            write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();

            // EXAMINE "INBOX"
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("EXAMINE"));
            write!(
                stream,
                "* 3 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();

            // UID SORT -> returns 30, 20, 10 (30 will be vanished)
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("UID SORT"));
            write!(stream, "* SORT 30 20 10\r\n{tag} OK sort\r\n").unwrap();

            // First FETCH batch: 20,30 -> unsolicited flags-only for 20, real header for 20 (with duplicate Subject/From), 30 missing
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("UID FETCH 20,30"));
            let hdr20 = b"From: First <first@example.com>\r\nFrom: Second <second@example.com>\r\nSubject: First Subject\r\nSubject: Second Subject\r\nDate: Mon, 1 Apr 2026 10:00:00 +0000\r\n\r\n";
            write!(
                stream,
                "* 1 FETCH (UID 20 FLAGS ())\r\n* 2 FETCH (UID 20 FLAGS (\\Seen) RFC822.SIZE 100 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                hdr20.len()
            )
            .unwrap();
            stream.write_all(hdr20).unwrap();
            write!(stream, ")\r\n{tag} OK fetch1\r\n").unwrap();

            // Backfill FETCH batch: 10
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("UID FETCH 10"));
            let hdr10 = b"From: Ten <ten@example.com>\r\nSubject: Tenth\r\nDate: Mon, 1 Apr 2026 09:00:00 +0000\r\n\r\n";
            write!(
                stream,
                "* 3 FETCH (UID 10 FLAGS () RFC822.SIZE 50 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                hdr10.len()
            )
            .unwrap();
            stream.write_all(hdr10).unwrap();
            write!(stream, ")\r\n{tag} OK fetch2\r\n").unwrap();
        });

        let mut criteria = SearchCriteria {
            limit: Some(2),
            ..default_test_criteria()
        };
        let rows = search(&mut session, &mut criteria).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.uid).collect::<Vec<_>>(),
            [20, 10],
            "vanished UID 30 should be backfilled with UID 10"
        );
        assert_eq!(rows[0].folder.as_deref(), Some("INBOX"));
        assert_eq!(rows[0].from, "First <first@example.com>");
        assert_eq!(rows[0].subject, "First Subject");
        assert_eq!(rows[1].folder.as_deref(), Some("INBOX"));
        server.join().unwrap();
    }

    #[test]
    fn row_fetch_skips_unsolicited_headerless_fetch() {
        use std::io::{BufRead, Write};

        let (mut session, server) = scripted_search_session("IMAP4rev1", |reader, stream| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            write!(
                stream,
                "* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            write!(
                stream,
                "* 1 FETCH (UID 5 FLAGS (\\Seen))\r\n{tag} OK fetch\r\n"
            )
            .unwrap();
        });

        let inbox = ListedMailbox::from_listed("INBOX".into()).unwrap();
        let mut mailbox = session.examine_listed(&inbox).unwrap();
        let rf = RowFetch {
            folder: &inbox,
            uid_validity: Some(1),
            exact_message_id: None,
        };
        let map = rf.fetch(&mut mailbox, &[5]).unwrap();
        assert!(map.is_empty(), "flags-only FETCH must not create blank row");
        server.join().unwrap();
    }

    #[test]
    fn extract_first_message_id_ignores_comments_and_exact_filter_rejects_case_mismatch() {
        let encoded_comment =
            b"Message-ID: (note =?UTF-8?Q?=29?= <abc@example.com>) <other@example.com>\r\n\r\n";
        let domain_literal = b"Message-ID: <other@[<abc@example.com>]>\r\n\r\n";
        let folded = b"Message-ID:\r\n <abc@example.com>\r\n\r\n";
        assert_eq!(
            extract_first_message_id(
                b"Message-ID: <other@example.com> (see <abc@example.com>)\r\n\r\n"
            )
            .as_deref(),
            Some("<other@example.com>")
        );
        assert_eq!(
            extract_first_message_id(encoded_comment).as_deref(),
            Some("<other@example.com>")
        );
        assert_eq!(
            extract_first_message_id(domain_literal).as_deref(),
            Some("<other@[<abc@example.com>]>")
        );
        assert_eq!(
            extract_first_message_id(folded).as_deref(),
            Some("<abc@example.com>")
        );
        assert_eq!(
            extract_first_message_id(b"Message-ID: <ABC@example.com>\r\n\r\n").as_deref(),
            Some("<ABC@example.com>")
        );
        assert_eq!(extract_first_message_id(b"Subject: No ID\r\n\r\n"), None);

        let inbox = ListedMailbox::from_listed("INBOX".into()).unwrap();
        let rf = RowFetch {
            folder: &inbox,
            uid_validity: Some(1),
            exact_message_id: Some("<abc@example.com>"),
        };
        let header_for = |uid, raw: &[u8]| FetchedHeader {
            uid,
            header_bytes: raw.to_vec(),
            size: 100,
            seen: false,
            answered: false,
            flagged: false,
            arrival: None,
        };
        assert_eq!(
            rf.row(&header_for(1, encoded_comment))
                .message_id
                .as_deref(),
            Some("<other@example.com>")
        );
        assert_eq!(
            rf.row(&header_for(2, folded)).message_id.as_deref(),
            Some("<abc@example.com>")
        );

        use std::io::{BufRead, Write};
        let h1 = b"Message-ID: <abc@example.com>\r\n\r\n";
        let h2 = b"Message-ID: <ABC@example.com>\r\n\r\n";
        let h3 = b"Message-ID: <other@example.com> (see <abc@example.com>)\r\n\r\n";
        let h4 = encoded_comment;

        let (mut session, server) = scripted_search_session("IMAP4rev1", move |reader, stream| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            write!(
                stream,
                "* 4 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap().to_string();
            assert!(
                line.contains("BODY.PEEK[HEADER.FIELDS (Message-ID)]"),
                "{line}"
            );
            for (uid, hdr) in [(1, &h1[..]), (2, &h2[..]), (3, &h3[..]), (4, &h4[..])] {
                write!(
                    stream,
                    "* {uid} FETCH (UID {uid} BODY[HEADER.FIELDS (Message-ID)] {{{}}}\r\n",
                    hdr.len()
                )
                .unwrap();
                stream.write_all(hdr).unwrap();
                write!(stream, ")\r\n").unwrap();
            }
            write!(stream, "{tag} OK fetch\r\n").unwrap();
        });

        let mut mailbox = session.examine_listed(&inbox).unwrap();
        let candidates = HashSet::from([1, 2, 3, 4]);
        let exact =
            filter_exact_message_id_uids(&mut mailbox, "INBOX", &candidates, "<abc@example.com>")
                .unwrap();
        assert_eq!(exact, HashSet::from([1]));
        server.join().unwrap();
    }

    #[test]
    fn exact_uid_search_ignores_unrequested_uids_from_sort_and_search() {
        use std::io::{BufRead, Write};

        let hdr5 = b"From: Target <t@example.com>\r\nSubject: Target\r\nDate: Mon, 1 Apr 2026 10:00:00 +0000\r\n\r\n";

        // 1. UID SORT path (with limit = Some(1), like `read --uid 5`):
        // server returns extra UID 99 ahead of requested UID 5.
        let (mut session, server) = scripted_search_session(
            "IMAP4rev1 SORT",
            move |reader, stream| {
                let mut read_cmd = || {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let tag = line.split_whitespace().next().unwrap().to_string();
                    (tag, line)
                };
                let (tag, _) = read_cmd();
                write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();
                let (tag, _) = read_cmd();
                write!(
                    stream,
                    "* 2 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{tag} OK [READ-ONLY] examine\r\n"
                )
                .unwrap();
                let (tag, cmd) = read_cmd();
                assert!(cmd.contains("UID SORT"), "{cmd}");
                write!(stream, "* SORT 99 5\r\n{tag} OK sort\r\n").unwrap();
                let (tag, cmd) = read_cmd();
                assert!(
                    cmd.contains("UID FETCH 5 "),
                    "must not fetch unrequested UID 99: {cmd}"
                );
                write!(
                stream,
                "* 1 FETCH (UID 5 FLAGS () RFC822.SIZE 100 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                hdr5.len()
            )
            .unwrap();
                stream.write_all(hdr5).unwrap();
                write!(stream, ")\r\n{tag} OK fetch\r\n").unwrap();
            },
        );
        let mut criteria = SearchCriteria {
            folder: "INBOX".to_string(),
            uids: vec![5],
            limit: Some(1),
            ..default_test_criteria()
        };
        let rows = search(&mut session, &mut criteria).unwrap();
        assert_eq!(rows.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![5]);
        server.join().unwrap();

        // 2. UID SEARCH path (no SORT capability): server returns extra UID 99 alongside 5.
        let (mut session, server) = scripted_search_session("IMAP4rev1", move |reader, stream| {
            let mut read_cmd = || {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let tag = line.split_whitespace().next().unwrap().to_string();
                (tag, line)
            };
            let (tag, _) = read_cmd();
            write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();
            let (tag, _) = read_cmd();
            write!(
                stream,
                "* 2 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("UID SEARCH"), "{cmd}");
            write!(stream, "* SEARCH 99 5\r\n{tag} OK search\r\n").unwrap();
            let (tag, cmd) = read_cmd();
            assert!(
                cmd.contains("UID FETCH 5 "),
                "must not fetch unrequested UID 99: {cmd}"
            );
            write!(
                stream,
                "* 1 FETCH (UID 5 FLAGS () RFC822.SIZE 100 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                hdr5.len()
            )
            .unwrap();
            stream.write_all(hdr5).unwrap();
            write!(stream, ")\r\n{tag} OK fetch\r\n").unwrap();
        });
        let mut criteria = SearchCriteria {
            folder: "INBOX".to_string(),
            uids: vec![5],
            ..default_test_criteria()
        };
        let rows = search(&mut session, &mut criteria).unwrap();
        assert_eq!(rows.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![5]);
        server.join().unwrap();
    }

    #[test]
    fn exact_uid_since_window_and_multichunk_search_ignore_unrequested_uids() {
        use std::io::{BufRead, Write};

        // 1. UID SEARCH ... SINCE narrowing path (uids.len() > NARROW_ABOVE with limit = Some(1)):
        // initial UID SEARCH returns >500 matching UIDs plus extra 999999; the 7-day SINCE window
        // returns extra 999999 alongside requested UID 5 with a fresh Date so it early-returns.
        let (year, month, day) = epoch_to_date(now_epoch_secs());
        let today = format_imap_date(day, month, year)
            .unwrap()
            .replace('-', " ");
        let fresh_hdr = format!(
            "From: Recent <r@example.com>\r\nSubject: Recent\r\nDate: {today} 12:00:00 +0000\r\n\r\n"
        )
        .into_bytes();
        let all_requested: Vec<u32> = (1..=(NARROW_ABOVE as u32 + 2)).collect();
        let initial_reply = format!(
            "* SEARCH 999999 {}\r\n",
            all_requested
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        );

        let fresh_hdr_clone = fresh_hdr.clone();
        let (mut session, server) = scripted_search_session("IMAP4rev1", move |reader, stream| {
            let mut read_cmd = || {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let tag = line.split_whitespace().next().unwrap().to_string();
                (tag, line)
            };
            let (tag, _) = read_cmd();
            write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();
            let (tag, _) = read_cmd();
            write!(
                stream,
                "* 600 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();
            let (tag, cmd) = read_cmd();
            assert!(cmd.contains("UID SEARCH UID "), "{cmd}");
            write!(stream, "{initial_reply}{tag} OK search\r\n").unwrap();

            let (tag, cmd) = read_cmd();
            assert!(cmd.contains(" SINCE "), "expected SINCE narrowing: {cmd}");
            write!(stream, "* SEARCH 999999 5\r\n{tag} OK since\r\n").unwrap();

            let (tag, cmd) = read_cmd();
            assert!(
                cmd.contains("UID FETCH 5 "),
                "SINCE window must not fetch unrequested UID 999999: {cmd}"
            );
            write!(
                stream,
                "* 1 FETCH (UID 5 FLAGS () RFC822.SIZE 100 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                fresh_hdr_clone.len()
            )
            .unwrap();
            stream.write_all(&fresh_hdr_clone).unwrap();
            write!(stream, ")\r\n{tag} OK fetch\r\n").unwrap();
        });
        let mut criteria = SearchCriteria {
            folder: "INBOX".to_string(),
            uids: all_requested,
            limit: Some(1),
            ..default_test_criteria()
        };
        let rows = search(&mut session, &mut criteria).unwrap();
        assert_eq!(rows.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![5]);
        server.join().unwrap();

        // 2. Multi-chunk UID SEARCH path (queries.len() > 1):
        // non-contiguous even UIDs split across 2 queries; server injects odd unrequested UIDs.
        let even_uids: Vec<u32> = (1..=1000).map(|i| i * 2).collect();
        let mut multi_criteria = SearchCriteria {
            folder: "INBOX".to_string(),
            uids: even_uids,
            ..default_test_criteria()
        };
        assert_eq!(build_queries(&multi_criteria).unwrap().len(), 2);

        let (mut session, server) = scripted_search_session("IMAP4rev1", move |reader, stream| {
            let mut read_cmd = || {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let tag = line.split_whitespace().next().unwrap().to_string();
                (tag, line)
            };
            let (tag, _) = read_cmd();
            write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();
            let (tag, _) = read_cmd();
            write!(
                stream,
                "* 2000 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n{tag} OK [READ-ONLY] examine\r\n"
            )
            .unwrap();

            let (tag, cmd1) = read_cmd();
            assert!(cmd1.contains("UID SEARCH UID "), "{cmd1}");
            write!(stream, "* SEARCH 999999 2\r\n{tag} OK search1\r\n").unwrap();

            let (tag, cmd2) = read_cmd();
            assert!(cmd2.contains("UID SEARCH UID "), "{cmd2}");
            write!(stream, "* SEARCH 999997 4\r\n{tag} OK search2\r\n").unwrap();

            let (tag, cmd) = read_cmd();
            assert!(
                cmd.contains("UID FETCH 2,4 "),
                "multi-chunk search must not fetch unrequested odd UIDs: {cmd}"
            );
            for uid in [2_u32, 4_u32] {
                write!(
                    stream,
                    "* {uid} FETCH (UID {uid} FLAGS () RFC822.SIZE 100 BODY[HEADER.FIELDS (Subject From Date Message-ID In-Reply-To References)] {{{}}}\r\n",
                    fresh_hdr.len()
                )
                .unwrap();
                stream.write_all(&fresh_hdr).unwrap();
                write!(stream, ")\r\n").unwrap();
            }
            write!(stream, "{tag} OK fetch\r\n").unwrap();
        });
        let rows = search(&mut session, &mut multi_criteria).unwrap();
        let mut got: Vec<u32> = rows.iter().map(|r| r.uid).collect();
        got.sort_unstable();
        assert_eq!(got, vec![2, 4]);
        server.join().unwrap();
    }

    #[test]
    fn find_created_mailbox_matches_exact_or_trailing_delimiter_without_double_encoding() {
        let listing = |name: &str, delimiter: Option<&str>| MailboxListing {
            name: name.to_string(),
            attributes: Vec::new(),
            delimiter: delimiter.map(str::to_string),
        };
        let boxes = vec![
            listing("INBOX", Some("/")),
            listing("R&--D", Some("/")),
            listing("Projects", Some("/")),
            listing("Notes", Some(".")),
        ];
        // Never double-encodes `R&-D` into `R&--D`.
        assert!(find_created_mailbox(&boxes, "R&-D").is_none());
        assert_eq!(
            find_created_mailbox(&boxes, "R&--D").map(|m| m.name.as_str()),
            Some("R&--D")
        );
        // Trailing hierarchy delimiter per RFC 3501 §6.3.3.
        assert_eq!(
            find_created_mailbox(&boxes, "Projects/").map(|m| m.name.as_str()),
            Some("Projects")
        );
        assert_eq!(
            find_created_mailbox(&boxes, "Notes.").map(|m| m.name.as_str()),
            Some("Notes")
        );
        assert!(find_created_mailbox(&boxes, "/").is_none());
        // Prefers exact match when both exist.
        let both = vec![
            listing("Projects", Some("/")),
            listing("Projects/", Some("/")),
        ];
        assert_eq!(
            find_created_mailbox(&both, "Projects/").map(|m| m.name.as_str()),
            Some("Projects/")
        );
        // INBOX remains case-insensitive.
        assert_eq!(
            find_created_mailbox(&boxes, "inbox").map(|m| m.name.as_str()),
            Some("INBOX")
        );
    }
}
