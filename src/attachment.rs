use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
#[cfg(unix)]
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{anyhow, bail, Context, Result};
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, ContentArrangement, Table};
use mailparse::{DispositionType, MailHeaderMap};
use serde::Serialize;

use crate::display;
use crate::fs::{create_output_file, write_created_file};

const MAX_FILENAME_BYTES: usize = 200;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PartId(Vec<usize>);

impl fmt::Display for PartId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(".")?;
            }
            write!(formatter, "{segment}")?;
        }
        Ok(())
    }
}

impl FromStr for PartId {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        if value.is_empty() {
            return Err("part ID cannot be empty".to_string());
        }

        let mut segments = Vec::new();
        for segment in value.split('.') {
            if segment.is_empty()
                || !segment.bytes().all(|byte| byte.is_ascii_digit())
                || segment.starts_with('0')
            {
                return Err(format!("invalid attachment part ID '{value}'"));
            }
            let number = segment
                .parse::<usize>()
                .map_err(|_| format!("invalid attachment part ID '{value}'"))?;
            if number == 0 {
                return Err(format!("invalid attachment part ID '{value}'"));
            }
            segments.push(number);
        }

        Ok(Self(segments))
    }
}

#[derive(Clone, Debug)]
pub struct ReceivedAttachment {
    pub part: PartId,
    pub filename: String,
    pub content_type: String,
    bytes: Vec<u8>,
}

impl ReceivedAttachment {
    pub fn size(&self) -> u64 {
        self.bytes.len() as u64
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedAttachment {
    pub part: PartId,
    pub filename: String,
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SavedAttachmentFileReceipt {
    pub part: String,
    pub filename: String,
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SaveAttachmentsReceipt {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub folder: String,
    pub uid: u32,
    pub dry_run: bool,
    pub output_dir: String,
    pub force: bool,
    pub saved: usize,
    pub files: Vec<SavedAttachmentFileReceipt>,
}

fn json_path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Output path is not valid UTF-8 and cannot be represented in JSON"))
}

#[allow(clippy::too_many_arguments)]
pub fn render_save_attachments_json(
    account: Option<&str>,
    folder: &str,
    uid: u32,
    dry_run: bool,
    output_dir: &Path,
    force: bool,
    saved_count: usize,
    files: &[SavedAttachment],
) -> Result<String> {
    let output_dir_str = json_path_string(output_dir)?;
    let mut receipt_files = Vec::with_capacity(files.len());
    for f in files {
        receipt_files.push(SavedAttachmentFileReceipt {
            part: f.part.to_string(),
            filename: f.filename.clone(),
            path: json_path_string(&f.path)?,
            size: f.size,
        });
    }
    let receipt = SaveAttachmentsReceipt {
        action: "save_attachments".to_string(),
        account: account.map(str::to_string),
        folder: folder.to_string(),
        uid,
        dry_run,
        output_dir: output_dir_str,
        force,
        saved: saved_count,
        files: receipt_files,
    };
    serde_json::to_string(&receipt).context("Failed to serialize attachment save receipt as JSON")
}

pub(crate) fn is_attachment(part: &mailparse::ParsedMail<'_>) -> bool {
    if part.get_content_disposition().disposition == DispositionType::Attachment {
        return true;
    }
    if part
        .headers
        .get_first_value("Content-Disposition")
        .is_some()
    {
        return false;
    }
    let mime = part.ctype.mimetype.to_ascii_lowercase();
    if mime == "message/rfc822" {
        return true;
    }
    if part.headers.get_first_value("Content-ID").is_some() {
        return false;
    }
    !mime.starts_with("text/")
        && !mime.starts_with("multipart/")
        && part.ctype.params.contains_key("name")
}

pub fn is_unsafe_filename_character(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn attachment_filename(part: &mailparse::ParsedMail<'_>) -> String {
    let disposition = part.get_content_disposition();
    disposition
        .params
        .get("filename")
        .cloned()
        .or_else(|| part.ctype.params.get("name").cloned())
        .unwrap_or_else(|| {
            if part.ctype.mimetype.eq_ignore_ascii_case("message/rfc822") {
                "message.eml".to_string()
            } else {
                "unnamed".to_string()
            }
        })
}

fn walk_attachment_parts<'a, F>(parsed: &'a mailparse::ParsedMail<'a>, mut visit: F)
where
    F: FnMut(PartId, &'a mailparse::ParsedMail<'a>),
{
    fn walk<'a, F>(part: &'a mailparse::ParsedMail<'a>, path: &mut Vec<usize>, visit: &mut F)
    where
        F: FnMut(PartId, &'a mailparse::ParsedMail<'a>),
    {
        if is_attachment(part) {
            visit(PartId(path.clone()), part);
            return;
        }

        for (index, child) in part.subparts.iter().enumerate() {
            path.push(index + 1);
            walk(child, path, visit);
            path.pop();
        }
    }

    if is_attachment(parsed) {
        visit(PartId(vec![1]), parsed);
        return;
    }

    for (index, child) in parsed.subparts.iter().enumerate() {
        let mut path = vec![index + 1];
        walk(child, &mut path, &mut visit);
    }
}

pub fn attachment_names(parsed: &mailparse::ParsedMail<'_>) -> Vec<String> {
    let mut names = Vec::new();
    walk_attachment_parts(parsed, |_, part| names.push(attachment_filename(part)));
    names
}

pub fn attachments_from_message(
    raw: &[u8],
    selected: &[PartId],
) -> Result<Vec<ReceivedAttachment>> {
    let parsed = mailparse::parse_mail(raw).context("Failed to parse message MIME")?;
    let mut requested = HashSet::new();
    for part in selected {
        if !requested.insert(part) {
            bail!("Duplicate attachment part {part}");
        }
    }
    if !selected.is_empty() {
        walk_attachment_parts(&parsed, |part, _| {
            requested.remove(&part);
        });
        if let Some(part) = requested.into_iter().next() {
            bail!("Attachment part {part} not found");
        }
    }
    let mut attachments = Vec::new();
    let mut decode_error = None;

    walk_attachment_parts(&parsed, |part, parsed_part| {
        if decode_error.is_some() || (!selected.is_empty() && !selected.contains(&part)) {
            return;
        }
        let filename = attachment_filename(parsed_part);
        match parsed_part.get_body_raw() {
            Ok(bytes) => attachments.push(ReceivedAttachment {
                part,
                filename,
                content_type: parsed_part.ctype.mimetype.to_lowercase(),
                bytes,
            }),
            Err(error) => {
                let safe_filename = display::sanitize_terminal_field(&filename);
                decode_error = Some(anyhow!(error).context(format!(
                    "Failed to decode attachment part {part} ('{safe_filename}')"
                )));
            }
        }
    });

    if let Some(error) = decode_error {
        return Err(error);
    }
    Ok(attachments)
}

pub fn render_attachment_table(attachments: &[ReceivedAttachment]) -> Option<String> {
    if attachments.is_empty() {
        return None;
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    table.set_header(["Part", "Filename", "Type", "Size"]);
    for attachment in attachments {
        table.add_row([
            Cell::new(attachment.part.to_string()),
            Cell::new(display::sanitize_terminal_field(&attachment.filename)),
            Cell::new(display::sanitize_terminal_field(&attachment.content_type)),
            Cell::new(display::format_size(attachment.size())),
        ]);
    }
    Some(table.to_string())
}

#[derive(Serialize)]
struct AttachmentJson<'a> {
    part: String,
    filename: &'a str,
    content_type: &'a str,
    size: u64,
}

pub fn render_attachments_json(attachments: &[ReceivedAttachment]) -> Result<String> {
    let rows = attachments
        .iter()
        .map(|attachment| AttachmentJson {
            part: attachment.part.to_string(),
            filename: &attachment.filename,
            content_type: &attachment.content_type,
            size: attachment.size(),
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&rows).context("Failed to serialize attachments as JSON")
}

/// Attachment metadata for `read --json`. Unlike `attachments_from_message`,
/// an undecodable part does not fail the listing; its `size` is `None`.
#[derive(Debug, Serialize)]
pub struct AttachmentSummary {
    pub part: String,
    pub filename: String,
    pub content_type: String,
    pub size: Option<u64>,
}

pub fn attachment_summaries(parsed: &mailparse::ParsedMail<'_>) -> Vec<AttachmentSummary> {
    let mut summaries = Vec::new();
    walk_attachment_parts(parsed, |part, parsed_part| {
        summaries.push(AttachmentSummary {
            part: part.to_string(),
            filename: attachment_filename(parsed_part),
            content_type: parsed_part.ctype.mimetype.to_lowercase(),
            size: parsed_part
                .get_body_raw()
                .ok()
                .map(|bytes| bytes.len() as u64),
        });
    });
    summaries
}

pub fn render_saved_receipt(saved: &SavedAttachment) -> String {
    format!(
        "Saved attachment: Part={} | File={} | Size={}",
        saved.part,
        safe_path(&saved.path),
        saved.size
    )
}

fn safe_path(path: &Path) -> String {
    display::sanitize_terminal_field(&path.as_os_str().to_string_lossy())
}

fn is_windows_invalid(character: char) -> bool {
    matches!(
        character,
        '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
    )
}

/// Reserved Win32 device names. Win32 ignores an extension and trailing
/// spaces after the device name, so `NUL .txt` and `COM¹.log` are devices too.
fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value[..boundary].to_string()
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 && name.len() - index <= 32 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

fn filename_with_suffix(name: &str, duplicate: Option<usize>) -> String {
    let (stem, extension) = split_extension(name);
    let suffix = duplicate
        .map(|number| format!(" ({number})"))
        .unwrap_or_default();
    let max_stem = MAX_FILENAME_BYTES - extension.len() - suffix.len();
    let mut filename = format!("{}{}{}", truncate_utf8(stem, max_stem), suffix, extension);
    // Windows drops trailing spaces and dots, which truncation can expose;
    // two planned names must not collapse into one file there.
    filename.truncate(filename.trim_end_matches([' ', '.']).len());
    filename
}

fn sanitized_filename(attachment: &ReceivedAttachment) -> String {
    let component = attachment
        .filename
        .split(['/', '\\'])
        .rfind(|component| !component.is_empty())
        .unwrap_or("");
    let mut name = component
        .chars()
        .map(|character| {
            if is_unsafe_filename_character(character) || is_windows_invalid(character) {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    name.truncate(name.trim_end_matches([' ', '.']).len());

    // Checks run on the bounded name: truncation and trimming can empty it
    // or leave a device name (`CON` followed by many spaces).
    let mut name = filename_with_suffix(&name, None);
    if name.is_empty() || matches!(name.as_str(), "." | "..") {
        name = format!("attachment-{}", attachment.part);
    }
    if name.starts_with('.') || is_windows_device_name(&name) {
        name.insert(0, '_');
        name = filename_with_suffix(&name, None);
    }
    name
}

fn selected_attachments<'a>(
    attachments: &'a [ReceivedAttachment],
    selected: &[PartId],
) -> Result<Vec<&'a ReceivedAttachment>> {
    if selected.is_empty() {
        return Ok(attachments.iter().collect());
    }

    let by_part = attachments
        .iter()
        .map(|attachment| (&attachment.part, attachment))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut resolved = Vec::with_capacity(selected.len());
    for part in selected {
        if !seen.insert(part) {
            bail!("Attachment part {part} was selected more than once");
        }
        let attachment = by_part
            .get(part)
            .copied()
            .ok_or_else(|| anyhow!("Attachment part {part} was not found"))?;
        resolved.push(attachment);
    }
    Ok(resolved)
}

fn plan_destinations<'a>(
    attachments: &'a [ReceivedAttachment],
    selected: &[PartId],
    output_dir: &Path,
) -> Result<Vec<(&'a ReceivedAttachment, PathBuf)>> {
    let selected = selected_attachments(attachments, selected)?;
    let mut allocated = HashSet::new();
    let mut planned = Vec::with_capacity(selected.len());

    for attachment in selected {
        let base = sanitized_filename(attachment);
        let mut duplicate = None;
        let filename = loop {
            let candidate = filename_with_suffix(&base, duplicate);
            if allocated.insert(candidate.to_uppercase()) {
                break candidate;
            }
            duplicate = Some(duplicate.map_or(2, |number| number + 1));
        };
        planned.push((attachment, output_dir.join(filename)));
    }
    Ok(planned)
}

/// Plan attachment destinations without creating directories or files.
pub fn plan_attachments(
    attachments: &[ReceivedAttachment],
    selected: &[PartId],
    output_dir: &Path,
) -> Result<Vec<SavedAttachment>> {
    let planned = plan_destinations(attachments, selected, output_dir)?;
    Ok(planned
        .into_iter()
        .map(|(attachment, path)| SavedAttachment {
            part: attachment.part.clone(),
            filename: attachment.filename.clone(),
            path,
            size: attachment.size(),
        })
        .collect())
}

pub fn save_attachments(
    attachments: &[ReceivedAttachment],
    selected: &[PartId],
    output_dir: &Path,
    force: bool,
) -> Result<Vec<SavedAttachment>> {
    let planned = plan_destinations(attachments, selected, output_dir)?;
    if planned.is_empty() {
        return Ok(Vec::new());
    }

    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "Failed to create attachment output directory {}",
            safe_path(output_dir)
        )
    })?;

    for (_, path) in &planned {
        match fs::symlink_metadata(path) {
            Ok(_) if !force => {
                bail!(
                    "Attachment destination already exists: {}; use --force to replace it",
                    safe_path(path)
                );
            }
            Ok(metadata)
                if !metadata.file_type().is_file() && !metadata.file_type().is_symlink() =>
            {
                bail!(
                    "Attachment destination is not a replaceable file: {}",
                    safe_path(path)
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to inspect attachment destination {}",
                        safe_path(path)
                    )
                });
            }
        }
    }

    // Filesystems that fold case or Unicode normalization can resolve two
    // planned names to one file; never let a later part replace an earlier one.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut created: HashSet<(u64, u64)> = HashSet::new();
    let mut saved = Vec::with_capacity(planned.len());
    for (attachment, path) in planned {
        if created_this_run(&created, &path)? {
            bail!(
                "Attachment destinations alias the same file: {}",
                safe_path(&path)
            );
        }
        let file = create_output_file(&path, force)
            .with_context(|| format!("Failed to create attachment {}", safe_path(&path)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file
                .metadata()
                .with_context(|| format!("Failed to inspect attachment {}", safe_path(&path)))?;
            created.insert((metadata.dev(), metadata.ino()));
        }
        write_created_file(file, &path, &attachment.bytes)
            .with_context(|| format!("Failed to write attachment {}", safe_path(&path)))?;
        saved.push(SavedAttachment {
            part: attachment.part.clone(),
            filename: attachment.filename.clone(),
            path,
            size: attachment.size(),
        });
    }

    Ok(saved)
}

/// Whether the entry at `path` (not following symlinks) is a file this run
/// already created. File identity is only available on Unix; elsewhere the
/// case-folded name planning is the only guard.
fn created_this_run(created: &HashSet<(u64, u64)>, path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(created.contains(&(metadata.dev(), metadata.ino()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "Failed to inspect attachment destination {}",
                    safe_path(path)
                )
            }),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (created, path);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(value: &str) -> PartId {
        value.parse().unwrap()
    }

    fn received(id: &str, filename: &str, bytes: &[u8]) -> ReceivedAttachment {
        ReceivedAttachment {
            part: part(id),
            filename: filename.to_string(),
            content_type: "application/octet-stream".to_string(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn selected_attachment_ignores_unselected_corrupt_payload_and_validates_first() {
        let raw = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n\
--x\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=bad.bin\r\nContent-Transfer-Encoding: base64\r\n\r\n%%%\r\n\
--x\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=good.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nZ29vZA==\r\n--x--";
        let valid = attachments_from_message(raw, &[part("2")]).unwrap();
        assert_eq!(valid[0].bytes, b"good");
        assert_eq!(valid.len(), 1);
        assert!(attachments_from_message(raw, &[part("1")])
            .unwrap_err()
            .to_string()
            .contains("bad.bin"));
        assert!(attachments_from_message(raw, &[part("2"), part("2")])
            .unwrap_err()
            .to_string()
            .contains("Duplicate"));
        assert!(attachments_from_message(raw, &[part("1"), part("3")])
            .unwrap_err()
            .to_string()
            .contains("not found"));
        assert!(attachments_from_message(raw, &[part("3")]).is_err());
    }

    #[test]
    fn upstream_depth_limit_controls_attachment_traversal() {
        let accepted = crate::read::nested_multipart_fixture(100);
        assert!(attachments_from_message(&accepted, &[]).unwrap().is_empty());
        let rejected = crate::read::nested_multipart_fixture(101);
        assert!(attachments_from_message(&rejected, &[])
            .unwrap_err()
            .to_string()
            .contains("Failed to parse message MIME"));
    }

    #[test]
    fn part_ids_are_canonical_one_based_paths() {
        for valid in ["1", "2", "2.1"] {
            assert_eq!(valid.parse::<PartId>().unwrap().to_string(), valid);
        }
        for invalid in [
            "", "0", "0.1", "1.0", ".1", "1.", "1..2", "01", "1.02", "+1", "-1", " 1", "1 ",
        ] {
            assert!(invalid.parse::<PartId>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn nested_mime_attachments_have_stable_ids_names_types_and_sizes() {
        let raw = b"Content-Type: multipart/mixed; boundary=outer\r\n\
\r\n\
--outer\r\n\
Content-Type: multipart/mixed; boundary=inner\r\n\
\r\n\
--inner\r\n\
Content-Type: text/plain\r\n\
\r\n\
body\r\n\
--inner\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename*=utf-8''r%C3%A9sum%C3%A9.bin\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
AAE=\r\n\
--inner--\r\n\
--outer\r\n\
Content-Type: IMAGE/PNG; name=legacy.png\r\n\
Content-Disposition: attachment\r\n\
\r\n\
png\r\n\
--outer\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment\r\n\
\r\n\
x\r\n\
--outer\r\n\
Content-Type: image/jpeg; name=inline.jpg\r\n\
Content-Disposition: inline; filename=inline.jpg\r\n\
\r\n\
jpeg\r\n\
--outer--\r\n";

        let attachments = attachments_from_message(raw, &[]).unwrap();
        assert_eq!(
            attachments
                .iter()
                .map(|attachment| attachment.part.to_string())
                .collect::<Vec<_>>(),
            ["1.2", "2", "3"]
        );
        assert_eq!(
            attachments
                .iter()
                .map(|attachment| attachment.filename.as_str())
                .collect::<Vec<_>>(),
            ["résumé.bin", "legacy.png", "unnamed"]
        );
        assert_eq!(
            attachments
                .iter()
                .map(|attachment| attachment.content_type.as_str())
                .collect::<Vec<_>>(),
            ["application/octet-stream", "image/png", "application/pdf"]
        );
        assert_eq!(
            attachments
                .iter()
                .map(ReceivedAttachment::size)
                .collect::<Vec<_>>(),
            [2, 3, 1]
        );

        let parsed = mailparse::parse_mail(raw).unwrap();
        assert_eq!(
            attachment_names(&parsed),
            ["résumé.bin", "legacy.png", "unnamed"]
        );
    }

    #[test]
    fn binary_transfer_decoding_is_byte_exact_and_errors_are_contextual() {
        let raw = b"Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=data.bin\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
AP8RgA0K";
        let attachments = attachments_from_message(raw, &[]).unwrap();
        assert_eq!(attachments[0].bytes, [0x00, 0xff, 0x11, 0x80, 0x0d, 0x0a]);

        let malformed = b"Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=bad.bin\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
%%%";
        let error = attachments_from_message(malformed, &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("part 1"));
        assert!(error.contains("bad.bin"));
    }

    #[test]
    fn renderers_sanitize_human_fields_and_preserve_json_data() {
        let attachments = vec![ReceivedAttachment {
            part: part("2.1"),
            filename: "safe\u{1b}]52;c;secret\u{7}\u{202e}name".to_string(),
            content_type: "application/\u{1b}[31mevil".to_string(),
            bytes: vec![1, 2, 3],
        }];

        let table = render_attachment_table(&attachments).unwrap();
        assert!(table.contains("Part"));
        assert!(table.contains("Filename"));
        assert!(table.contains("Type"));
        assert!(table.contains("Size"));
        assert!(!table.contains("secret"));
        assert!(!table.contains('\u{1b}'));
        assert!(!table.contains('\u{202e}'));

        let json = render_attachments_json(&attachments).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let object = value[0].as_object().unwrap();
        assert_eq!(object.len(), 4);
        assert_eq!(object["part"], "2.1");
        assert_eq!(object["filename"], attachments[0].filename);
        assert_eq!(object["content_type"], attachments[0].content_type);
        assert_eq!(object["size"], 3);
        assert_eq!(render_attachments_json(&[]).unwrap(), "[]");
        assert!(render_attachment_table(&[]).is_none());
    }

    #[test]
    fn planned_names_are_direct_bounded_nonhidden_and_case_unique() {
        let overlong = "éééééééééé".repeat(30);
        let spaced = format!("{} {}", "a".repeat(199), "b".repeat(10));
        let all_spaces = format!("{}x", " ".repeat(200));
        let padded_device = format!("CON{}x", " ".repeat(197));
        let names = [
            "../escape",
            "a/b",
            "a\\b",
            ".",
            "..",
            ".hidden",
            "",
            "///",
            overlong.as_str(),
            "bad\u{1b}\u{202e}.txt",
            "CON.txt",
            "CON.tar.gz",
            "con.TXT",
            "same.txt",
            "SAME.TXT",
            "NUL .txt",
            "COM¹.log",
            "CONOUT$",
            spaced.as_str(),
            all_spaces.as_str(),
            padded_device.as_str(),
        ];
        let attachments = names
            .iter()
            .enumerate()
            .map(|(index, name)| received(&(index + 1).to_string(), name, b""))
            .collect::<Vec<_>>();
        let output = Path::new("output");
        let planned = plan_destinations(&attachments, &[], output).unwrap();
        let mut lowercase = HashSet::new();

        for (_, path) in &planned {
            assert_eq!(path.parent(), Some(output));
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(!name.starts_with('.'), "{name}");
            assert!(name.len() <= MAX_FILENAME_BYTES, "{name}");
            assert!(lowercase.insert(name.to_lowercase()), "{name}");
            assert!(!name.ends_with([' ', '.']), "{name:?}");
        }
        assert_eq!(planned[0].1.file_name().unwrap(), "escape");
        assert_eq!(planned[1].1.file_name().unwrap(), "b");
        assert_eq!(planned[2].1.file_name().unwrap(), "b (2)");
        assert_eq!(planned[5].1.file_name().unwrap(), "_.hidden");
        assert_eq!(planned[10].1.file_name().unwrap(), "_CON.txt");
        assert_eq!(planned[11].1.file_name().unwrap(), "_CON.tar.gz");
        assert_eq!(planned[12].1.file_name().unwrap(), "_con (2).TXT");
        assert_eq!(planned[14].1.file_name().unwrap(), "SAME (2).TXT");
        assert_eq!(planned[15].1.file_name().unwrap(), "_NUL .txt");
        assert_eq!(planned[16].1.file_name().unwrap(), "_COM¹.log");
        assert_eq!(planned[17].1.file_name().unwrap(), "_CONOUT$");
        assert_eq!(
            planned[18].1.file_name().unwrap().to_str().unwrap(),
            "a".repeat(199)
        );
        assert_eq!(planned[19].1.file_name().unwrap(), "attachment-20");
        assert_eq!(planned[20].1.file_name().unwrap(), "_CON");
    }

    #[cfg(unix)]
    #[test]
    fn a_destination_aliasing_a_file_saved_this_run_is_detected() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.bin");
        let alias = directory.path().join("alias.bin");
        fs::write(&first, b"first").unwrap();
        // A hard link stands in for a name a case- or normalization-folding
        // filesystem resolves to the same file.
        fs::hard_link(&first, &alias).unwrap();
        let metadata = fs::metadata(&first).unwrap();
        let created = HashSet::from([(metadata.dev(), metadata.ino())]);

        assert!(created_this_run(&created, &alias).unwrap());
        assert!(!created_this_run(&created, &directory.path().join("new.bin")).unwrap());
        assert!(!created_this_run(&HashSet::new(), &alias).unwrap());
    }

    #[test]
    fn selector_errors_create_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let attachments = vec![received("1", "one.bin", b"one")];

        assert!(save_attachments(&attachments, &[part("2")], &missing, false).is_err());
        assert!(!missing.exists());
        assert!(save_attachments(&attachments, &[part("1"), part("1")], &missing, false).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn collision_preflight_prevents_partial_writes_and_force_is_explicit() {
        let directory = tempfile::tempdir().unwrap();
        let attachments = vec![
            received("1", "one.bin", b"one"),
            received("2", "two.bin", b"two"),
        ];
        fs::write(directory.path().join("two.bin"), b"sentinel").unwrap();

        let error = save_attachments(&attachments, &[], directory.path(), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("already exists"));
        assert!(!directory.path().join("one.bin").exists());
        assert_eq!(
            fs::read(directory.path().join("two.bin")).unwrap(),
            b"sentinel"
        );

        let saved = save_attachments(&attachments, &[], directory.path(), true).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(fs::read(directory.path().join("one.bin")).unwrap(), b"one");
        assert_eq!(fs::read(directory.path().join("two.bin")).unwrap(), b"two");
        #[cfg(unix)]
        for name in ["one.bin", "two.bin"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(directory.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{name} mode {mode:o}");
        }
    }

    #[test]
    fn force_replaces_symlinks_but_rejects_nonfiles() {
        let directory = tempfile::tempdir().unwrap();
        let attachment = received("1", "target.bin", &[0x00, 0xff, 0x11]);
        let destination = directory.path().join("target.bin");

        fs::create_dir(&destination).unwrap();
        let error = save_attachments(
            std::slice::from_ref(&attachment),
            &[],
            directory.path(),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not a replaceable file"));
        fs::remove_dir(&destination).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;

            let listener = UnixListener::bind(&destination).unwrap();
            let error = save_attachments(
                std::slice::from_ref(&attachment),
                &[],
                directory.path(),
                true,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("not a replaceable file"));
            drop(listener);
            fs::remove_file(&destination).unwrap();

            std::os::unix::fs::symlink(directory.path().join("outside"), &destination).unwrap();
            save_attachments(
                std::slice::from_ref(&attachment),
                &[],
                directory.path(),
                true,
            )
            .unwrap();
            assert!(!fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read(destination).unwrap(), [0x00, 0xff, 0x11]);
        }
    }

    #[test]
    fn rfc822_and_named_nontext_without_disposition_are_attachments() {
        let raw = b"Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: text/plain\r\n\r\nBody\r\n\
--m\r\nContent-Type: application/pdf; name=\"report.pdf\"\r\n\r\npdf-bytes\r\n\
--m\r\nContent-Type: message/rfc822\r\n\r\nFrom: a@example.com\r\nSubject: Fwd\r\n\r\nhi\r\n\
--m\r\nContent-Type: image/png; name=\"inline.png\"\r\nContent-Disposition: inline; filename=\"inline.png\"\r\n\r\npng\r\n\
--m--";
        let attachments = attachments_from_message(raw, &[]).unwrap();
        assert_eq!(
            attachments
                .iter()
                .map(|a| (
                    a.part.to_string(),
                    a.filename.as_str(),
                    a.content_type.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("2".to_string(), "report.pdf", "application/pdf"),
                ("3".to_string(), "message.eml", "message/rfc822"),
            ]
        );
    }

    #[test]
    fn plan_destinations_deduplicates_using_ntfs_upcase_folding() {
        // Greek lowercase sigma (U+03C3) and final sigma (U+03C2) have distinct
        // `.to_lowercase()` forms but both `.to_uppercase()` to `Σ`.
        let attachments = vec![
            received("1", "σ.txt", b"one"),
            received("2", "ς.txt", b"two"),
        ];
        let dir = Path::new("out");
        let planned = plan_destinations(&attachments, &[], dir).unwrap();
        let names: Vec<_> = planned
            .iter()
            .map(|(_, p)| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["σ.txt", "ς (2).txt"]);
    }

    #[test]
    fn dispositionless_content_id_inline_parts_are_excluded_unless_explicitly_attached() {
        let raw = b"Content-Type: multipart/related; boundary=r\r\n\r\n\
--r\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@example.com\">\r\n\
--r\nContent-Type: image/png; name=\"logo.png\"\r\nContent-ID: <logo@example.com>\r\n\r\npng1\r\n\
--r\nContent-Type: image/png; name=\"explicit.png\"\r\nContent-ID: <explicit@example.com>\r\nContent-Disposition: attachment; filename=\"explicit.png\"\r\n\r\npng2\r\n\
--r\nContent-Type: application/pdf; name=\"doc.pdf\"\r\n\r\npdf\r\n\
--r--";
        let attachments = attachments_from_message(raw, &[]).unwrap();
        assert_eq!(
            attachments
                .iter()
                .map(|a| (a.part.to_string(), a.filename.as_str()))
                .collect::<Vec<_>>(),
            [
                ("3".to_string(), "explicit.png"),
                ("4".to_string(), "doc.pdf")
            ]
        );
    }

    #[test]
    fn plan_attachments_and_save_receipt_json_preserve_order_raw_fields_and_optional_account() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("does-not-exist");
        let attachments = vec![
            received("1", "dup\u{1b}.bin", b"one"),
            received("2", "dup\u{1b}.bin", b"twotwo"),
        ];
        let planned = plan_attachments(&attachments, &[part("2"), part("1")], &out_dir).unwrap();
        assert!(!out_dir.exists());
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].part, part("2"));
        assert_eq!(planned[0].filename, "dup\u{1b}.bin");
        assert_eq!(planned[0].size, 6);
        assert_eq!(planned[1].part, part("1"));
        assert_eq!(planned[1].size, 3);
        assert_ne!(planned[0].path, planned[1].path);

        let unnamed_json =
            render_save_attachments_json(None, "Caf&AOk-", 42, true, &out_dir, false, 0, &planned)
                .unwrap();
        let value: serde_json::Value = serde_json::from_str(&unnamed_json).unwrap();
        assert!(!value.as_object().unwrap().contains_key("account"));
        assert_eq!(value["action"], "save_attachments");
        assert_eq!(value["folder"], "Caf&AOk-");
        assert_eq!(value["uid"], 42);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["output_dir"], out_dir.to_string_lossy().as_ref());
        assert_eq!(value["force"], false);
        assert_eq!(value["saved"], 0);
        assert_eq!(value["files"][0]["part"], "2");
        assert_eq!(value["files"][0]["filename"], "dup\u{1b}.bin");
        assert_eq!(value["files"][0]["size"], 6);
        assert_eq!(value["files"][1]["part"], "1");

        let named_json = render_save_attachments_json(
            Some("work"),
            "INBOX",
            7,
            false,
            &out_dir,
            true,
            2,
            &planned,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&named_json).unwrap();
        assert_eq!(value["account"], "work");
        assert_eq!(value["dry_run"], false);
        assert_eq!(value["force"], true);
        assert_eq!(value["saved"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn render_save_attachments_json_rejects_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let bad_dir = PathBuf::from(OsString::from_vec(vec![b'o', b'u', b't', 0xff]));
        let err = render_save_attachments_json(None, "INBOX", 1, true, &bad_dir, false, 0, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("UTF-8"), "{err}");

        let ok_dir = PathBuf::from("out");
        let bad_file = SavedAttachment {
            part: part("1"),
            filename: "a.bin".to_string(),
            path: bad_dir.join("a.bin"),
            size: 1,
        };
        let err =
            render_save_attachments_json(None, "INBOX", 1, false, &ok_dir, false, 1, &[bad_file])
                .unwrap_err()
                .to_string();
        assert!(err.contains("UTF-8"), "{err}");
    }
}
