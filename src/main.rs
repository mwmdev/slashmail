use slashmail::{attachment, config, connection, delete, display, draft, export, read, search};

use anyhow::{bail, Context, Result};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, Color, Table};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

#[derive(Parser)]
#[command(
    name = "slashmail",
    version,
    about = "IMAP CLI for searching, managing, and inspecting email"
)]
struct Cli {
    /// IMAP host [default: 127.0.0.1]
    #[arg(long, global = true, help_heading = "Connection Options")]
    host: Option<String>,

    /// IMAP port [default: 1143 plain, 993 TLS]
    #[arg(long, global = true, help_heading = "Connection Options")]
    port: Option<u16>,

    /// Use TLS (required for remote IMAP servers)
    #[arg(long, global = true, help_heading = "Connection Options")]
    tls: bool,

    /// IMAP username
    #[arg(
        short,
        long,
        env = "SLASHMAIL_USER",
        global = true,
        help_heading = "Connection Options"
    )]
    user: Option<String>,

    /// IMAP connect and I/O timeout in seconds [default: 10s connect, 30s I/O]
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..=config::MAX_TIMEOUT_SECS),
        global = true,
        help_heading = "Connection Options"
    )]
    timeout: Option<u64>,

    /// Path to config file
    #[arg(
        long,
        global = true,
        conflicts_with = "no_config",
        help_heading = "Connection Options"
    )]
    config: Option<PathBuf>,

    /// Ignore the default config file
    #[arg(
        long,
        global = true,
        conflicts_with = "config",
        help_heading = "Connection Options"
    )]
    no_config: bool,

    /// Named account from config to use
    #[arg(
        long,
        global = true,
        conflicts_with = "all_accounts",
        help_heading = "Connection Options"
    )]
    account: Option<String>,

    /// Query all configured accounts (read-only commands only)
    #[arg(
        long,
        global = true,
        conflicts_with = "account",
        help_heading = "Connection Options"
    )]
    all_accounts: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Save a new unsent email draft
    Draft(DraftArgs),
    /// Save an unsent reply draft for one message UID
    Reply(ReplyArgs),
    /// List or save attachments from one message UID
    Attachments(AttachmentsArgs),
    /// Search messages by criteria
    Search(SearchArgs),
    /// Display the content of matching messages
    Read(ReadArgs),
    /// Search + delete matching messages (move to Trash)
    Delete(DeleteArgs),
    /// Search + move matching messages to a folder
    Move(MoveArgs),
    /// Search + export matching messages as .eml files
    Export(ExportArgs),
    /// Search + set/unset flags on matching messages
    Mark(MarkArgs),
    /// Count matching messages (no body fetch)
    Count(CountArgs),
    /// Show mailbox quota usage
    Quota(QuotaArgs),
    /// Show per-folder message statistics
    Status(StatusArgs),
    /// Manage IMAP folders
    Folder(FolderArgs),
    /// Generate shell completions
    Completions {
        /// Shell to generate for (bash, zsh, fish, powershell, elvish)
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Generate man page
    #[command(hide = true)]
    Manpage,
}

#[derive(Parser)]
struct DraftArgs {
    /// Recipient mailbox (repeat once per recipient)
    #[arg(long, required = true)]
    to: Vec<String>,

    /// Cc mailbox (repeat once per recipient)
    #[arg(long)]
    cc: Vec<String>,

    /// Bcc mailbox (repeat once per recipient)
    #[arg(long)]
    bcc: Vec<String>,

    /// Draft subject
    #[arg(long, default_value = "", hide_default_value = true)]
    subject: String,

    /// Treat stdin as an HTML body (overrides draft_format)
    #[arg(long, conflicts_with = "plain")]
    html: bool,

    /// Treat stdin as a plain-text body (overrides draft_format)
    #[arg(long)]
    plain: bool,

    /// Local file to attach (repeat once per file)
    #[arg(long, value_name = "PATH")]
    attach: Vec<PathBuf>,

    /// Destination Drafts mailbox
    #[arg(long)]
    drafts_folder: Option<String>,

    /// Print the saved-draft receipt as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct ReplyArgs {
    /// UID of the source message
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    uid: u32,

    /// Folder containing the source message [default: configured default_folder, or INBOX]
    #[arg(short, long)]
    folder: Option<String>,

    /// Reply only to the sender (Reply-To, or From), omitting other To/Cc recipients
    #[arg(long)]
    sender_only: bool,

    /// Override derived To recipients (repeat once per recipient)
    #[arg(long)]
    to: Vec<String>,

    /// Override derived Cc recipients (repeat once per recipient)
    #[arg(long)]
    cc: Vec<String>,

    /// Bcc mailbox (repeat once per recipient)
    #[arg(long)]
    bcc: Vec<String>,

    /// Treat stdin as an HTML body (overrides draft_format)
    #[arg(long, conflicts_with = "plain")]
    html: bool,

    /// Treat stdin as a plain-text body (overrides draft_format)
    #[arg(long)]
    plain: bool,

    /// Omit the quoted original message
    #[arg(long)]
    no_quote: bool,

    /// Local file to attach (repeat once per file)
    #[arg(long, value_name = "PATH")]
    attach: Vec<PathBuf>,

    /// Destination Drafts mailbox
    #[arg(long)]
    drafts_folder: Option<String>,

    /// Print the saved-draft receipt as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct AttachmentsArgs {
    /// UID of the source message
    #[arg(value_parser = clap::value_parser!(u32).range(1..))]
    uid: u32,

    /// Folder containing the source message [default: configured default_folder, or INBOX]
    #[arg(short, long)]
    folder: Option<String>,

    /// Output metadata or save receipt as JSON
    #[arg(long)]
    json: bool,

    /// Save attachments instead of listing them
    #[arg(long)]
    save: bool,

    /// MIME part to save (repeat once per part)
    #[arg(long, value_name = "PART", requires = "save")]
    part: Vec<attachment::PartId>,

    /// Directory for saved attachments
    #[arg(short = 'o', long, value_name = "DIR", requires = "save")]
    output_dir: Option<PathBuf>,

    /// Replace existing regular files or symlinks
    #[arg(long, requires = "save")]
    force: bool,

    /// Show what would be saved without writing files
    #[arg(long, requires = "save")]
    dry_run: bool,
}

#[derive(Parser)]
struct FilterArgs {
    /// Folder to search [default: configured default_folder, or INBOX]
    #[arg(short, long, conflicts_with = "all_folders")]
    folder: Option<String>,

    /// Search across all folders (excludes Trash, Junk/Spam, All Mail, and folders inside them)
    #[arg(long)]
    all_folders: bool,

    /// Subject contains
    #[arg(long)]
    subject: Option<String>,

    /// From address contains
    #[arg(long)]
    from: Option<String>,

    /// To address contains
    #[arg(long)]
    to: Option<String>,

    /// CC address contains
    #[arg(long)]
    cc: Option<String>,

    /// Message body contains
    #[arg(long)]
    body: Option<String>,

    /// Headers or body contains
    #[arg(long)]
    text: Option<String>,

    /// Only read messages
    #[arg(long, conflicts_with = "unseen")]
    seen: bool,

    /// Only unread messages
    #[arg(long, conflicts_with = "seen")]
    unseen: bool,

    /// Messages since date (YYYY-MM-DD or 7d, 2w, 3m, 1y)
    #[arg(long)]
    since: Option<String>,

    /// Messages before date (YYYY-MM-DD or 7d, 2w, 3m, 1y)
    #[arg(long)]
    before: Option<String>,

    /// Messages larger than N bytes (supports K/M suffix)
    #[arg(long)]
    larger: Option<String>,

    /// Messages smaller than N bytes (supports K/M suffix)
    #[arg(long)]
    smaller: Option<String>,

    /// Only flagged/starred messages
    #[arg(long, conflicts_with = "unflagged")]
    flagged: bool,

    /// Only unflagged messages
    #[arg(long, conflicts_with = "flagged")]
    unflagged: bool,

    /// Only replied-to messages
    #[arg(long, conflicts_with = "unanswered")]
    answered: bool,

    /// Only unanswered messages
    #[arg(long, conflicts_with = "answered")]
    unanswered: bool,

    /// Only draft messages
    #[arg(long)]
    draft: bool,

    /// Exact Message-ID header match (bare or <angle-bracketed>)
    #[arg(long, value_name = "ID")]
    message_id: Option<String>,

    /// Messages in a thread matching ID in Message-ID, In-Reply-To, or References
    #[arg(long, value_name = "ID")]
    thread: Option<String>,
}

#[derive(Parser)]
struct SearchArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Limit number of results
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct ReadArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Limit number of messages to display [default: 1]
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Target message UID in the selected folder (repeat once per UID)
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = UID_CONFLICTS
    )]
    uid: Vec<u32>,

    /// Output as JSON
    #[arg(long)]
    json: bool,
}

/// Argument IDs that conflict with `--uid` on `read`, `delete`, `move`, `mark`, and `export`.
const UID_CONFLICTS: [&str; 21] = [
    "all_folders",
    "limit",
    "subject",
    "from",
    "to",
    "cc",
    "body",
    "text",
    "seen",
    "unseen",
    "since",
    "before",
    "larger",
    "smaller",
    "flagged",
    "unflagged",
    "answered",
    "unanswered",
    "draft",
    "message_id",
    "thread",
];

#[derive(Parser)]
struct DeleteArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Target message UID in the selected folder (repeat once per UID)
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = UID_CONFLICTS
    )]
    uid: Vec<u32>,

    /// Destination trash folder [default: configured trash_folder, or Trash]
    #[arg(long)]
    trash_folder: Option<String>,

    /// Limit number of messages to act on
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Skip confirmation (batch mode)
    #[arg(long)]
    yes: bool,

    /// Show what would be deleted without acting
    #[arg(long)]
    dry_run: bool,

    /// Output result as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct MoveArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Target message UID in the selected folder (repeat once per UID)
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = UID_CONFLICTS
    )]
    uid: Vec<u32>,

    /// Destination folder
    #[arg(long)]
    dest: String,

    /// Create the destination folder if it does not exist
    #[arg(long)]
    create_dest: bool,

    /// Limit number of messages to act on
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Skip confirmation
    #[arg(long)]
    yes: bool,

    /// Show what would be moved without acting
    #[arg(long)]
    dry_run: bool,

    /// Output result as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct ExportArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Target message UID in the selected folder (repeat once per UID)
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = UID_CONFLICTS
    )]
    uid: Vec<u32>,

    /// Limit number of results
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Output directory for .eml files (default: current directory)
    #[arg(short, long)]
    output_dir: Option<PathBuf>,

    /// Skip confirmation
    #[arg(long)]
    yes: bool,

    /// Overwrite existing .eml files
    #[arg(long)]
    force: bool,

    /// Show what would be exported without writing files
    #[arg(long)]
    dry_run: bool,

    /// Output result as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("mark_action")
        .required(true)
        .multiple(true)
        .args(["read", "unread", "set_flagged", "clear_flagged"])
))]
struct MarkArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Target message UID in the selected folder (repeat once per UID)
    #[arg(
        long,
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with_all = UID_CONFLICTS
    )]
    uid: Vec<u32>,

    /// Mark as read (\Seen)
    #[arg(long, conflicts_with = "unread")]
    read: bool,

    /// Mark as unread (remove \Seen)
    #[arg(long, conflicts_with = "read")]
    unread: bool,

    /// Set \Flagged
    #[arg(long, conflicts_with = "clear_flagged")]
    set_flagged: bool,

    /// Remove \Flagged
    #[arg(long, conflicts_with = "set_flagged")]
    clear_flagged: bool,

    /// Limit number of messages to act on
    #[arg(short = 'n', long)]
    limit: Option<usize>,

    /// Skip confirmation
    #[arg(long)]
    yes: bool,

    /// Show what would be changed without acting
    #[arg(long)]
    dry_run: bool,

    /// Output result as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CountArgs {
    #[command(flatten)]
    filter: FilterArgs,

    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct QuotaArgs {
    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct StatusArgs {
    /// Output as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct FolderArgs {
    #[command(subcommand)]
    command: FolderCommands,
}

#[derive(Subcommand)]
enum FolderCommands {
    /// Create a new IMAP folder
    Create(FolderCreateArgs),
}

#[derive(Parser)]
struct FolderCreateArgs {
    /// Folder name to create
    name: String,

    /// Succeed without creating if the folder already exists
    #[arg(long)]
    if_not_exists: bool,

    /// Show what would be created without acting
    #[arg(long)]
    dry_run: bool,

    /// Output result as JSON
    #[arg(long)]
    json: bool,
}

impl FilterArgs {
    fn to_criteria(&self, limit: Option<usize>, default_folder: &str) -> search::SearchCriteria {
        search::SearchCriteria {
            folder: self
                .folder
                .clone()
                .unwrap_or_else(|| default_folder.to_string()),
            all_folders: self.all_folders,
            uids: Vec::new(),
            subject: self.subject.clone(),
            from: self.from.clone(),
            to: self.to.clone(),
            cc: self.cc.clone(),
            body: self.body.clone(),
            text: self.text.clone(),
            seen: self.seen,
            unseen: self.unseen,
            since: self.since.clone(),
            before: self.before.clone(),
            larger: self.larger.clone(),
            smaller: self.smaller.clone(),
            flagged: self.flagged,
            unflagged: self.unflagged,
            answered: self.answered,
            unanswered: self.unanswered,
            draft: self.draft,
            message_id: self.message_id.clone(),
            thread: self.thread.clone(),
            limit,
            client_order: false,
        }
    }
}

#[cfg(unix)]
fn dotenv_security_warning(dotenv_path: &Path) -> Result<Option<String>> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::symlink_metadata(dotenv_path).with_context(|| {
        format!(
            "Failed to inspect environment file: {}",
            dotenv_path.display()
        )
    })?;
    let safe_path = display::sanitize_terminal_field(&dotenv_path.display().to_string());
    if metadata.file_type().is_symlink() {
        return Ok(Some(format!(
            "Warning: environment file '{safe_path}' is a symlink; use a regular file with `chmod 600`"
        )));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Ok(Some(format!(
            "Warning: environment file '{safe_path}' is accessible by group or others; run `chmod 600 {safe_path}`"
        )));
    }
    Ok(None)
}

fn load_config_dotenv(config_path: &Path) -> Result<()> {
    let dotenv_path = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".env");
    if !dotenv_path.try_exists().with_context(|| {
        format!(
            "Failed to inspect environment file: {}",
            dotenv_path.display()
        )
    })? {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(warning) = dotenv_security_warning(&dotenv_path)? {
        eprintln!("{warning}");
    }
    dotenvy::from_path(&dotenv_path)
        .with_context(|| format!("Failed to load environment file: {}", dotenv_path.display()))
}

fn missing_password_prompt_context(account: &config::ResolvedAccount) -> String {
    match account
        .pass_env
        .as_deref()
        .or_else(|| account.name.is_none().then_some("SLASHMAIL_PASS"))
    {
        Some(var) => format!(
            "Password prompt failed (set {var} in the environment or adjacent .env for non-interactive use)"
        ),
        None => format!(
            "Password prompt failed (configure pass_env on account '{}' for non-interactive use)",
            display::sanitize_terminal_field(account.label())
        ),
    }
}

fn get_password_for_account(account: &config::ResolvedAccount) -> Result<String> {
    if let Some(env_name) = &account.pass_env {
        if let Ok(p) = std::env::var(env_name) {
            if !p.is_empty() {
                return Ok(p);
            }
        }
    } else if account.name.is_none() {
        if let Ok(p) = std::env::var("SLASHMAIL_PASS") {
            if !p.is_empty() {
                return Ok(p);
            }
        }
    }

    let prompt = account
        .name
        .as_ref()
        .map(|name| format!("IMAP password for {name}:"))
        .unwrap_or_else(|| "IMAP password:".to_string());
    inquire::Password::new(&prompt)
        .without_confirmation()
        .prompt()
        .with_context(|| missing_password_prompt_context(account))
}

struct DraftCredential(String);

impl DraftCredential {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for DraftCredential {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

fn draft_credential_with<F>(
    account: &config::ResolvedAccount,
    mut environment: F,
) -> Result<DraftCredential>
where
    F: FnMut(&str) -> Option<String>,
{
    let variable = match account.pass_env.as_deref() {
        Some(variable) => variable,
        None if account.name.is_none() => "SLASHMAIL_PASS",
        None => {
            bail!(
                "Account '{}' must configure pass_env for draft and reply commands",
                account.label()
            )
        }
    };
    let password = environment(variable)
        .filter(|password| !password.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Required password environment variable '{variable}' is missing or empty"
            )
        })?;
    Ok(DraftCredential(password))
}

#[cfg(test)]
fn read_draft_body_with<R, F>(
    account: &config::ResolvedAccount,
    environment: F,
    reader: R,
) -> Result<(DraftCredential, String)>
where
    R: Read,
    F: FnMut(&str) -> Option<String>,
{
    let (credential, attachments, body) = prepare_draft_with(account, &[], environment, reader)?;
    debug_assert!(attachments.is_empty());
    Ok((credential, body))
}

fn prepare_draft_with<R, F>(
    account: &config::ResolvedAccount,
    attachment_paths: &[PathBuf],
    environment: F,
    mut reader: R,
) -> Result<(DraftCredential, Vec<draft::DraftAttachment>, String)>
where
    R: Read,
    F: FnMut(&str) -> Option<String>,
{
    connection::ensure_secure_transport(&account.host, account.tls)?;
    let credential = draft_credential_with(account, environment)?;
    let attachments = load_attachments(attachment_paths)?;
    let mut body = String::new();
    reader
        .read_to_string(&mut body)
        .context("Failed to read the draft body from stdin")?;
    Ok((credential, attachments, body))
}

fn load_attachments(paths: &[PathBuf]) -> Result<Vec<draft::DraftAttachment>> {
    paths.iter().map(|path| load_attachment(path)).collect()
}

fn load_attachment(path: &Path) -> Result<draft::DraftAttachment> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Attachment path {} has no valid Unicode basename",
                safe_attachment_path(path)
            )
        })?
        .to_string();
    if filename
        .chars()
        .any(attachment::is_unsafe_filename_character)
    {
        bail!(
            "Attachment path {} has a disallowed basename",
            safe_attachment_path(path)
        );
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = options
        .open(path)
        .with_context(|| format!("Failed to open attachment {}", safe_attachment_path(path)))?;
    let metadata = file.metadata().with_context(|| {
        format!(
            "Failed to inspect attachment {}",
            safe_attachment_path(path)
        )
    })?;
    if !metadata.file_type().is_file() {
        bail!(
            "Attachment path {} is not a regular file",
            safe_attachment_path(path)
        );
    }
    let bytes = read_attachment_bytes(&mut file, path)?;
    let content_type = mime_guess::from_ext(
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or(""),
    )
    .first_or_octet_stream()
    .into();

    Ok(draft::DraftAttachment {
        filename,
        content_type,
        bytes,
    })
}

fn read_attachment_bytes(file: &mut File, path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to read attachment {}", safe_attachment_path(path))
                });
            }
        };
        if read == 0 {
            return Ok(bytes);
        }
        bytes.try_reserve(read).with_context(|| {
            format!(
                "Failed to allocate memory for attachment {}",
                safe_attachment_path(path)
            )
        })?;
        bytes.extend_from_slice(&buffer[..read]);
    }
}

fn safe_attachment_path(path: &Path) -> String {
    let raw = path.as_os_str().to_string_lossy();
    let mut escaped = String::from("\"");
    for character in raw.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            character if attachment::is_unsafe_filename_character(character) => {
                escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

struct DraftSessionFactory<'a> {
    account: &'a config::ResolvedAccount,
    credential: DraftCredential,
}

impl DraftSessionFactory<'_> {
    fn connect(&self) -> Result<connection::ImapSession> {
        connection::connect_with_timeouts(
            &self.account.host,
            self.account.port,
            self.account.tls,
            &self.account.user,
            self.credential.expose(),
            connection::ImapTimeouts::from_secs_option(self.account.timeout_secs),
        )
        .map_err(|_| anyhow::anyhow!("Failed to connect or authenticate the draft account"))
    }
}

fn draft_sender(account: &config::ResolvedAccount) -> Result<lettre::message::Mailbox> {
    let value = account.sender.as_deref().unwrap_or(&account.user);
    draft::parse_mailbox(value, "sender").map_err(|_| {
        if account.sender.is_some() {
            anyhow::anyhow!("The configured sender is not a valid mailbox")
        } else {
            anyhow::anyhow!(
                "The IMAP username is not a sender mailbox; configure sender for this account"
            )
        }
    })
}

fn parse_recipient_flags(values: &[String], field: &str) -> Result<Vec<lettre::message::Mailbox>> {
    values
        .iter()
        .map(|value| draft::parse_mailbox(value, field))
        .collect()
}

fn resolve_drafts_folder(
    session: &mut connection::ImapSession,
    account: &config::ResolvedAccount,
    command_override: Option<&str>,
) -> Result<String> {
    let mailboxes = draft::DraftMailboxSession::list_mailboxes(session)?;
    draft::resolve_destination(
        command_override,
        account.drafts_folder.as_deref(),
        &mailboxes,
    )
}

/// The folder `count`, `reply`, and `attachments` open: the listed name when
/// the server lists the requested one (in either form), else the validated
/// name as typed, since servers may open mailboxes they do not list or match
/// names case-insensitively. Returns the validated mailbox and its terminal form.
fn source_folder(
    session: &mut connection::ImapSession,
    requested: &str,
) -> Result<(slashmail::model::ValidatedMailbox, String)> {
    Ok(match search::lookup_listed_mailbox(session, requested)? {
        Some(listed) => {
            let shown = display::sanitize_folder_name(&listed);
            (listed.into_validated(), shown)
        }
        None => (
            slashmail::model::ValidatedMailbox::new(requested)?,
            display::sanitize_terminal_field(requested),
        ),
    })
}

/// The source message's raw folder name, terminal folder name, and raw bytes.
fn fetch_source_message(
    session: &mut connection::ImapSession,
    folder: &str,
    uid: u32,
) -> Result<(String, String, Vec<u8>)> {
    let (folder, safe_folder) = source_folder(session, folder)?;
    let mut mailbox = session
        .examine_source(&folder)
        .map_err(|_| anyhow::anyhow!("Failed to examine source folder '{safe_folder}'"))?;
    let requested = std::collections::HashSet::from([uid]);
    let messages = mailbox
        .fetch_raw_bodies(&uid.to_string(), &requested)
        .map_err(|_| {
            anyhow::anyhow!("Failed to fetch source message UID {uid} from '{safe_folder}'")
        })?;
    Ok((
        folder.into_inner(),
        safe_folder,
        draft::require_exact_source(messages, uid)?,
    ))
}

fn draft_receipt(
    account: &config::ResolvedAccount,
    folder: &str,
    uid: u32,
    composed: &draft::ComposedDraft,
) -> draft::DraftReceipt {
    draft::DraftReceipt {
        account: account.label().to_string(),
        folder: folder.to_string(),
        uid,
        message_id: composed.message_id.clone(),
        to: composed.to.iter().map(ToString::to_string).collect(),
        cc: composed.cc.iter().map(ToString::to_string).collect(),
        bcc: composed.bcc.iter().map(ToString::to_string).collect(),
        subject: composed.subject.clone(),
    }
}

fn report_save_outcome(
    outcome: draft::SaveOutcome,
    account: &config::ResolvedAccount,
    folder: &str,
    composed: &draft::ComposedDraft,
    json: bool,
) -> Result<()> {
    match outcome {
        draft::SaveOutcome::Saved { uid } => {
            let receipt = draft_receipt(account, folder, uid, composed);
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&receipt)
                        .context("Failed to serialize draft receipt as JSON")?
                );
            } else {
                println!("{}", draft::render_receipt(&receipt));
            }
            Ok(())
        }
        draft::SaveOutcome::SavedUidUnresolved => {
            bail!(
                "The draft was saved, but its UID could not be resolved; inspect the Drafts folder before retrying"
            )
        }
        draft::SaveOutcome::Unknown => {
            bail!(
                "The APPEND outcome is unknown after the connection was lost; inspect the Drafts folder before retrying"
            )
        }
    }
}

fn save_draft(
    factory: &DraftSessionFactory<'_>,
    session: &mut connection::ImapSession,
    folder: &str,
    composed: &draft::ComposedDraft,
) -> Result<draft::SaveOutcome> {
    draft::save_composed_draft(
        session,
        || {
            factory
                .connect()
                .map(|session| Box::new(session) as Box<dyn draft::DraftMailboxSession>)
        },
        folder,
        composed,
    )
}

fn draft_body_format(html: bool, plain: bool, configured: draft::BodyFormat) -> draft::BodyFormat {
    if html {
        draft::BodyFormat::Html
    } else if plain {
        draft::BodyFormat::Plain
    } else {
        configured
    }
}

fn cmd_draft(account: &config::ResolvedAccount, args: &DraftArgs) -> Result<()> {
    let sender = draft_sender(account)?;
    let to = parse_recipient_flags(&args.to, "To")?;
    let cc = parse_recipient_flags(&args.cc, "Cc")?;
    let bcc = parse_recipient_flags(&args.bcc, "Bcc")?;
    let (credential, attachments, body) = prepare_draft_with(
        account,
        &args.attach,
        |name| std::env::var(name).ok(),
        std::io::stdin(),
    )?;
    let factory = DraftSessionFactory {
        account,
        credential,
    };
    let mut session = factory.connect()?;
    let folder = resolve_drafts_folder(&mut session, account, args.drafts_folder.as_deref())?;
    let composed = draft::compose_new_draft_with_attachments(
        draft::NewDraftInput {
            sender,
            to,
            cc,
            bcc,
            subject: args.subject.clone(),
            body,
            format: draft_body_format(args.html, args.plain, account.draft_format),
        },
        attachments,
    )?;
    let outcome = save_draft(&factory, &mut session, &folder, &composed);
    let _ = session.logout();
    report_save_outcome(outcome?, account, &folder, &composed, args.json)
}

fn cmd_reply(account: &config::ResolvedAccount, args: &ReplyArgs) -> Result<()> {
    let sender = draft_sender(account)?;
    let to = parse_recipient_flags(&args.to, "To")?;
    let cc = parse_recipient_flags(&args.cc, "Cc")?;
    let bcc = parse_recipient_flags(&args.bcc, "Bcc")?;
    let (credential, attachments, body) = prepare_draft_with(
        account,
        &args.attach,
        |name| std::env::var(name).ok(),
        std::io::stdin(),
    )?;
    let factory = DraftSessionFactory {
        account,
        credential,
    };
    let mut session = factory.connect()?;
    let folder = resolve_drafts_folder(&mut session, account, args.drafts_folder.as_deref())?;
    let source_folder = args.folder.as_deref().unwrap_or(&account.default_folder);
    let (_, _, source) = fetch_source_message(&mut session, source_folder, args.uid)?;
    let composed = draft::compose_reply_draft_with_attachments(
        draft::ReplyDraftInput {
            sender,
            source: &source,
            body,
            format: draft_body_format(args.html, args.plain, account.draft_format),
            quote_original: !args.no_quote,
            sender_only: args.sender_only,
            to,
            cc,
            bcc,
        },
        attachments,
    )?;
    let outcome = save_draft(&factory, &mut session, &folder, &composed);
    let _ = session.logout();
    report_save_outcome(outcome?, account, &folder, &composed, args.json)
}

fn cmd_attachments(
    session: &mut connection::ImapSession,
    args: &AttachmentsArgs,
    default_folder: &str,
    account_name: Option<&str>,
) -> Result<()> {
    let folder = args.folder.as_deref().unwrap_or(default_folder);
    let sp = display::spinner(&format!("Inspecting attachments for UID {}...", args.uid));
    let (raw_folder, attachments) =
        fetch_source_message(session, folder, args.uid).and_then(|(raw_folder, shown, raw)| {
            let attachments = attachment::attachments_from_message(
                &raw,
                if args.save { &args.part } else { &[] },
            )
            .with_context(|| {
                format!(
                    "Failed to inspect attachments for UID {} in '{}'",
                    args.uid, shown
                )
            })?;
            Ok((raw_folder, attachments))
        })?;
    sp.finish();

    if !args.save {
        if args.json {
            println!("{}", attachment::render_attachments_json(&attachments)?);
        } else if let Some(table) = attachment::render_attachment_table(&attachments) {
            println!("{table}");
        } else {
            println!("No attachments found.");
        }
        return Ok(());
    }

    let output_dir = args
        .output_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));

    if attachments.is_empty() && args.part.is_empty() {
        if args.json {
            println!(
                "{}",
                attachment::render_save_attachments_json(
                    account_name,
                    &raw_folder,
                    args.uid,
                    args.dry_run,
                    &output_dir,
                    args.force,
                    0,
                    &[],
                )?
            );
        } else {
            println!("No attachments found.");
        }
        return Ok(());
    }

    if args.dry_run {
        if args.json {
            let planned = attachment::plan_attachments(&attachments, &args.part, &output_dir)?;
            println!(
                "{}",
                attachment::render_save_attachments_json(
                    account_name,
                    &raw_folder,
                    args.uid,
                    true,
                    &output_dir,
                    args.force,
                    0,
                    &planned,
                )?
            );
            return Ok(());
        }
        if let Some(table) = attachment::render_attachment_table(&attachments) {
            println!("{table}");
        }
        let safe_dir = display::sanitize_terminal_field(&output_dir.display().to_string());
        if args.force {
            println!(
                "Dry run: would save {} attachment(s) to {safe_dir} (replacing existing files/symlinks).",
                attachments.len()
            );
        } else {
            println!(
                "Dry run: would save {} attachment(s) to {safe_dir}.",
                attachments.len()
            );
        }
        return Ok(());
    }

    let saved = attachment::save_attachments(&attachments, &args.part, &output_dir, args.force)?;
    if args.json {
        println!(
            "{}",
            attachment::render_save_attachments_json(
                account_name,
                &raw_folder,
                args.uid,
                false,
                &output_dir,
                args.force,
                saved.len(),
                &saved,
            )?
        );
    } else {
        for receipt in &saved {
            println!("{}", attachment::render_saved_receipt(receipt));
        }
    }
    Ok(())
}

fn with_account_session<T, F>(account: &config::ResolvedAccount, f: F) -> Result<T>
where
    F: FnOnce(&mut connection::ImapSession) -> Result<T>,
{
    connection::ensure_secure_transport(&account.host, account.tls)
        .with_context(|| format!("Account '{}'", safe_label(account)))?;
    let mut pass = get_password_for_account(account)?;

    let sp = display::spinner(&format!("Connecting to {}...", safe_label(account)));
    let session_result = connection::connect_with_timeouts(
        &account.host,
        account.port,
        account.tls,
        &account.user,
        &pass,
        connection::ImapTimeouts::from_secs_option(account.timeout_secs),
    )
    .with_context(|| format!("Account '{}'", safe_label(account)));
    sp.finish();

    // Clear password from memory on both success and error paths.
    pass.zeroize();

    let mut session = session_result?;
    let result = f(&mut session);
    let _ = session.logout();
    result
}

fn safe_label(account: &config::ResolvedAccount) -> String {
    display::sanitize_terminal_field(account.label())
}

/// Format one per-account error as a single inert terminal line prefixed once
/// with `Account '<label>': `.
fn format_account_error(account: &config::ResolvedAccount, err: &anyhow::Error) -> String {
    let prefix = format!("Account '{}': ", safe_label(account));
    let rendered = render_error(err);
    if rendered.starts_with(&prefix) {
        rendered
    } else {
        format!("{prefix}{rendered}")
    }
}

/// Return true when `err` came from the user explicitly aborting an interactive
/// password prompt (Ctrl-C or Escape), which should stop a multi-account run
/// immediately rather than continuing to subsequent accounts.
fn is_user_abort(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<inquire::InquireError>(),
            Some(
                inquire::InquireError::OperationInterrupted
                    | inquire::InquireError::OperationCanceled
            )
        )
    })
}

fn flush_account_failures(failures: &[String]) {
    for failure in failures {
        eprintln!("Error: {failure}");
    }
}

/// Emit each failed account's sanitized error to stderr and return a summary error.
fn report_account_failures(failures: &[String], total_accounts: usize) -> Result<()> {
    if failures.is_empty() {
        return Ok(());
    }
    flush_account_failures(failures);
    bail!("{} of {} accounts failed", failures.len(), total_accounts)
}

fn tag_messages(messages: &mut [display::MessageRow], account: &config::ResolvedAccount) {
    if let Some(name) = &account.name {
        for msg in messages {
            msg.account = Some(name.clone());
        }
    }
}

fn sort_and_limit_messages(messages: &mut Vec<display::MessageRow>, limit: Option<usize>) {
    messages.sort_by_key(|message| std::cmp::Reverse(message.sort_time()));
    if let Some(n) = limit {
        messages.truncate(n);
    }
}

fn search_accounts(
    accounts: &[config::ResolvedAccount],
    filter: &FilterArgs,
    limit: Option<usize>,
) -> Result<(Vec<display::MessageRow>, Vec<String>)> {
    let mut all_messages = Vec::new();
    let mut succeeded = 0usize;
    let mut failures = Vec::new();

    for account in accounts {
        let result = with_account_session(account, |session| {
            let sp = display::spinner(&format!("Searching {}...", safe_label(account)));
            let mut criteria = filter.to_criteria(limit, &account.default_folder);
            criteria.client_order = accounts.len() > 1;
            let messages = search::search(session, &mut criteria);
            sp.finish();
            messages
        });
        match result {
            Ok(mut messages) => {
                tag_messages(&mut messages, account);
                all_messages.extend(messages);
                succeeded += 1;
            }
            Err(err) if accounts.len() > 1 && !is_user_abort(&err) => {
                failures.push(format_account_error(account, &err));
            }
            Err(err) => {
                flush_account_failures(&failures);
                return Err(err);
            }
        }
    }

    if accounts.len() > 1 && succeeded == 0 {
        report_account_failures(&failures, accounts.len())?;
    }

    if accounts.len() > 1 {
        sort_and_limit_messages(&mut all_messages, limit);
    }

    Ok((all_messages, failures))
}

fn command_supports_all_accounts(command: &Commands) -> bool {
    match command {
        Commands::Read(args) => args.uid.is_empty(),
        Commands::Search(_) | Commands::Count(_) | Commands::Quota(_) | Commands::Status(_) => true,
        _ => false,
    }
}

fn reject_all_accounts_if_unsupported(cli: &Cli) -> Result<()> {
    if !cli.all_accounts || command_supports_all_accounts(&cli.command) {
        return Ok(());
    }
    if matches!(&cli.command, Commands::Read(_)) {
        bail!("read --uid selects messages in one account; use --account <NAME> instead of --all-accounts");
    }
    bail!(
        "--all-accounts is only supported for search, read, count, status, and quota; use --account <NAME> for this command"
    );
}

#[derive(Debug, Clone, serde::Serialize)]
struct QuotaRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    resource: String,
    used: u64,
    limit: u64,
}

enum QuotaOutcome {
    Supported(Vec<QuotaRow>),
    Unsupported,
}

fn fetch_quota_rows(
    session: &mut connection::ImapSession,
    account: &config::ResolvedAccount,
) -> Result<QuotaOutcome> {
    if !session.has_capability("QUOTA") {
        return Ok(QuotaOutcome::Unsupported);
    }

    let resources = session.quota_resources("INBOX")?;

    Ok(QuotaOutcome::Supported(
        resources
            .into_iter()
            .map(|resource| QuotaRow {
                account: account.name.clone(),
                resource: resource.name,
                used: resource.used,
                limit: resource.limit,
            })
            .collect(),
    ))
}

fn display_quota_rows(rows: &[QuotaRow], include_account: bool) {
    if rows.is_empty() {
        println!("No quota information available.");
        return;
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    let mut header = vec!["Resource", "Used", "Limit", "Usage"];
    if include_account {
        header.insert(0, "Account");
    }
    table.set_header(header);

    for row in rows {
        let (used_str, limit_str) = if row.resource.eq_ignore_ascii_case("STORAGE") {
            // STORAGE values are in KB
            (
                display::format_size(row.used * 1024),
                display::format_size(row.limit * 1024),
            )
        } else {
            (row.used.to_string(), row.limit.to_string())
        };

        let pct = if row.limit > 0 {
            row.used as f64 / row.limit as f64 * 100.0
        } else {
            0.0
        };
        let pct_str = format!("{pct:.1}%");

        let mut cells = Vec::new();
        if include_account {
            cells.push(Cell::new(display::sanitize_terminal_field(
                row.account.as_deref().unwrap_or(""),
            )));
        }
        cells.push(Cell::new(display::sanitize_terminal_field(&row.resource)));
        cells.push(Cell::new(&used_str));
        cells.push(Cell::new(&limit_str));
        let pct_cell = if pct >= 90.0 {
            Cell::new(&pct_str).fg(Color::Red)
        } else if pct >= 75.0 {
            Cell::new(&pct_str).fg(Color::Yellow)
        } else {
            Cell::new(&pct_str)
        };
        cells.push(pct_cell);
        table.add_row(cells);
    }

    println!("{table}");
}

fn render_quota_json(rows: &[QuotaRow]) -> Result<String> {
    serde_json::to_string(rows).context("Failed to serialize quota as JSON")
}

fn cmd_quota_accounts(accounts: &[config::ResolvedAccount], json: bool) -> Result<()> {
    let include_account =
        accounts.len() > 1 || accounts.iter().any(|account| account.name.is_some());
    let mut rows = Vec::new();
    let mut supported_count = 0usize;
    let mut unsupported_warnings = Vec::new();
    let mut failures = Vec::new();

    for account in accounts {
        let result = with_account_session(account, |session| {
            let sp = display::spinner(&format!("Fetching quota for {}...", safe_label(account)));
            let result = fetch_quota_rows(session, account);
            sp.finish();
            result
        });
        match result {
            Ok(QuotaOutcome::Supported(mut account_rows)) => {
                rows.append(&mut account_rows);
                supported_count += 1;
            }
            Ok(QuotaOutcome::Unsupported) if accounts.len() > 1 => {
                unsupported_warnings.push(format!(
                    "Account '{}': server does not support QUOTA extension (RFC 2087)",
                    safe_label(account)
                ));
            }
            Ok(QuotaOutcome::Unsupported) => {
                bail!(
                    "Account '{}': server does not support QUOTA extension (RFC 2087)",
                    account.label()
                );
            }
            Err(err) if accounts.len() > 1 && !is_user_abort(&err) => {
                failures.push(format_account_error(account, &err));
            }
            Err(err) => {
                for warning in &unsupported_warnings {
                    eprintln!("Warning: {warning}");
                }
                flush_account_failures(&failures);
                return Err(err);
            }
        }
    }

    if accounts.len() > 1 && supported_count == 0 {
        for warning in &unsupported_warnings {
            eprintln!("Warning: {warning}");
        }
        if !failures.is_empty() {
            report_account_failures(&failures, accounts.len())?;
        }
        bail!("No accounts support the QUOTA extension (RFC 2087)");
    }

    if json {
        println!("{}", render_quota_json(&rows)?);
    } else {
        display_quota_rows(&rows, include_account);
    }
    for warning in &unsupported_warnings {
        eprintln!("Warning: {warning}");
    }
    report_account_failures(&failures, accounts.len())
}

#[derive(Debug, Clone, serde::Serialize)]
struct StatusRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    folder: String,
    messages: Option<u32>,
    unseen: Option<u32>,
    recent: Option<u32>,
}

fn fetch_status_rows(
    session: &mut connection::ImapSession,
    account: &config::ResolvedAccount,
) -> Result<Vec<StatusRow>> {
    let folders = session.list_all().context("Failed to list folders")?;

    // Containers such as Gmail's `[Gmail]` hold no messages and refuse STATUS.
    Ok(folders
        .into_iter()
        .filter(|mailbox| mailbox.is_selectable())
        .map(|mailbox| {
            // A failed or malformed STATUS leaves counts unknown rather than zero.
            let counts = session.status_counts(&mailbox.name).unwrap_or_default();
            StatusRow {
                account: account.name.clone(),
                folder: mailbox.name,
                messages: counts.messages,
                unseen: counts.unseen,
                recent: counts.recent,
            }
        })
        .collect())
}

fn status_cell(value: Option<u32>) -> Cell {
    value.map(Cell::new).unwrap_or_else(|| Cell::new("?"))
}

fn display_status_rows(rows: &[StatusRow], include_account: bool) {
    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    let mut header = vec!["Folder", "Messages", "Unseen", "Recent"];
    if include_account {
        header.insert(0, "Account");
    }
    table.set_header(header);

    let mut total_messages: u32 = 0;
    let mut total_unseen: u32 = 0;
    let mut total_recent: u32 = 0;

    for row in rows {
        total_messages += row.messages.unwrap_or(0);
        total_unseen += row.unseen.unwrap_or(0);
        total_recent += row.recent.unwrap_or(0);

        let mut cells = Vec::new();
        if include_account {
            cells.push(Cell::new(display::sanitize_terminal_field(
                row.account.as_deref().unwrap_or(""),
            )));
        }
        cells.push(Cell::new(display::sanitize_folder_name(&row.folder)));
        cells.push(status_cell(row.messages));
        cells.push(status_cell(row.unseen));
        cells.push(status_cell(row.recent));
        table.add_row(cells);
    }

    // Total row
    let mut total_row = Vec::new();
    if include_account {
        total_row.push(Cell::new("Total").fg(Color::Cyan));
        total_row.push(Cell::new("").fg(Color::Cyan));
    } else {
        total_row.push(Cell::new("Total").fg(Color::Cyan));
    }
    total_row.push(Cell::new(total_messages).fg(Color::Cyan));
    total_row.push(Cell::new(total_unseen).fg(Color::Cyan));
    total_row.push(Cell::new(total_recent).fg(Color::Cyan));
    table.add_row(total_row);

    println!("{table}");
}

fn render_status_json(rows: &[StatusRow]) -> Result<String> {
    serde_json::to_string(rows).context("Failed to serialize status as JSON")
}

fn cmd_status_accounts(accounts: &[config::ResolvedAccount], json: bool) -> Result<()> {
    let include_account =
        accounts.len() > 1 || accounts.iter().any(|account| account.name.is_some());
    let mut rows = Vec::new();
    let mut succeeded = 0usize;
    let mut failures = Vec::new();

    for account in accounts {
        let result = with_account_session(account, |session| {
            let sp = display::spinner(&format!(
                "Fetching folder status for {}...",
                safe_label(account)
            ));
            let result = fetch_status_rows(session, account);
            sp.finish();
            result
        });
        match result {
            Ok(mut account_rows) => {
                rows.append(&mut account_rows);
                succeeded += 1;
            }
            Err(err) if accounts.len() > 1 && !is_user_abort(&err) => {
                failures.push(format_account_error(account, &err));
            }
            Err(err) => {
                flush_account_failures(&failures);
                return Err(err);
            }
        }
    }

    if accounts.len() > 1 && succeeded == 0 {
        return report_account_failures(&failures, accounts.len());
    }

    if json {
        println!("{}", render_status_json(&rows)?);
    } else {
        display_status_rows(&rows, include_account);
    }
    report_account_failures(&failures, accounts.len())
}

fn json_path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("--output-dir must be valid UTF-8 when --json is set"))
}

fn validate_json_output_dir(output_dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = output_dir {
        json_path_string(dir)?;
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct CreateFolderReceipt {
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    folder: String,
    dry_run: bool,
    created: bool,
}

fn cmd_folder_create(
    session: &mut connection::ImapSession,
    args: &FolderCreateArgs,
    account_name: Option<&str>,
) -> Result<()> {
    let wire_name = session.wire_create_name(&args.name)?;
    if let Some(existing) = search::lookup_mailbox_for_create(session, &args.name, &wire_name)? {
        if !existing.is_selectable() {
            bail!(
                "Folder '{}' already exists as a non-selectable container",
                display::sanitize_folder_name(&existing.name)
            );
        }
        if !args.if_not_exists {
            bail!(
                "Folder '{}' already exists",
                display::sanitize_folder_name(&existing.name)
            );
        }
        if args.json {
            let receipt = CreateFolderReceipt {
                action: "create_folder",
                account: account_name.map(str::to_string),
                folder: existing.name,
                dry_run: args.dry_run,
                created: false,
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize folder create receipt as JSON")?
            );
        } else if args.dry_run {
            println!(
                "Dry run: folder '{}' already exists.",
                display::sanitize_folder_name(&existing.name)
            );
        } else {
            println!(
                "Folder '{}' already exists.",
                display::sanitize_folder_name(&existing.name)
            );
        }
        return Ok(());
    }

    let shown = display::sanitize_folder_name(&wire_name);

    if args.dry_run {
        if args.json {
            let receipt = CreateFolderReceipt {
                action: "create_folder",
                account: account_name.map(str::to_string),
                folder: wire_name,
                dry_run: true,
                created: false,
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize folder create receipt as JSON")?
            );
        } else {
            println!("Dry run: would create folder '{shown}'.");
        }
        return Ok(());
    }

    let sp = display::spinner(&format!("Creating folder '{shown}'..."));
    let create_res = session
        .create_mailbox(&wire_name)
        .with_context(|| format!("Failed to create folder '{shown}'"));
    sp.finish();
    create_res?;

    let listed_name = search::lookup_created_mailbox(session, &wire_name)?
        .map(|mailbox| mailbox.name)
        .unwrap_or(wire_name);

    if args.json {
        let receipt = CreateFolderReceipt {
            action: "create_folder",
            account: account_name.map(str::to_string),
            folder: listed_name,
            dry_run: false,
            created: true,
        };
        println!(
            "{}",
            serde_json::to_string(&receipt)
                .context("Failed to serialize folder create receipt as JSON")?
        );
    } else {
        println!(
            "Created folder '{}'.",
            display::sanitize_folder_name(&listed_name)
        );
    }
    Ok(())
}

fn cmd_export(
    session: &mut connection::ImapSession,
    args: &ExportArgs,
    default_folder: &str,
    account_name: Option<&str>,
) -> Result<()> {
    let mut criteria = args.filter.to_criteria(args.limit, default_folder);
    criteria.uids = args.uid.clone();
    let sp = display::spinner("Searching...");
    let mut messages = search::search(session, &mut criteria)?;
    sp.finish();
    search::ensure_all_uids_present(&criteria.uids, &messages, &criteria.folder)?;
    if let Some(account) = account_name {
        for msg in &mut messages {
            msg.account = Some(account.to_string());
        }
    }

    let out_dir = args
        .output_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));

    if messages.is_empty() {
        if args.json {
            let receipt = export::ExportReceipt {
                action: "export".to_string(),
                account: account_name.map(str::to_string),
                dry_run: args.dry_run,
                output_dir: json_path_string(&out_dir)?,
                force: args.force,
                matched: 0,
                exported: 0,
                skipped: 0,
                vanished: 0,
                files: Vec::new(),
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize export receipt as JSON")?
            );
            return Ok(());
        }
        println!("No messages found.");
        return Ok(());
    }

    if !args.json {
        display::display_messages_with_folder(&messages, criteria.all_folders);
    }

    if args.dry_run {
        if args.json {
            let output_dir = json_path_string(&out_dir)?;
            let planned = export::plan_export_entries(&messages, &criteria.folder, &out_dir)?;
            let matched = planned.len();
            let mut files = Vec::with_capacity(matched);
            for (folder, uid, path) in planned {
                files.push(export::ExportFileReceipt {
                    folder,
                    uid,
                    path: json_path_string(&path)?,
                    status: export::ExportFileStatus::Planned,
                });
            }
            let receipt = export::ExportReceipt {
                action: "export".to_string(),
                account: account_name.map(str::to_string),
                dry_run: true,
                output_dir,
                force: args.force,
                matched,
                exported: 0,
                skipped: 0,
                vanished: 0,
                files,
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize export receipt as JSON")?
            );
            return Ok(());
        }
        let planned = export::plan_export_paths(&messages, &criteria.folder, &out_dir)?;
        let safe_dir = display::sanitize_terminal_field(&out_dir.display().to_string());
        for path in &planned {
            println!(
                "  {}",
                display::sanitize_terminal_field(&path.display().to_string())
            );
        }
        if args.force {
            println!(
                "Dry run: would export {} message(s) to {safe_dir} (overwriting existing .eml files).",
                planned.len()
            );
        } else {
            println!(
                "Dry run: would export {} message(s) to {safe_dir}.",
                planned.len()
            );
        }
        return Ok(());
    }

    if !args.yes {
        let confirm = inquire::Confirm::new(&format!(
            "Export {} message(s) to {}?",
            messages.len(),
            display::sanitize_terminal_field(&out_dir.display().to_string())
        ))
        .with_default(false)
        .prompt()
        .context("Prompt failed (use --yes to skip confirmation or --dry-run to preview)")?;

        if !confirm {
            println!("Aborted.");
            return Ok(());
        }
    }

    let sp = display::spinner("Exporting...");
    let receipt = export::export_messages_with_receipt(
        session,
        &messages,
        &criteria.folder,
        &out_dir,
        args.force,
        args.json,
        account_name,
    )?;
    sp.finish();

    if args.json {
        println!(
            "{}",
            serde_json::to_string(&receipt)
                .context("Failed to serialize export receipt as JSON")?
        );
        return Ok(());
    }

    print!(
        "Exported {} message(s) to {}",
        receipt.exported,
        display::sanitize_terminal_field(&out_dir.display().to_string())
    );
    if receipt.skipped > 0 {
        print!(" ({} skipped, already exported)", receipt.skipped);
    }
    println!();
    Ok(())
}

fn validate_mark_flags(read: bool, unread: bool, flagged: bool, unflagged: bool) -> Result<()> {
    if !read && !unread && !flagged && !unflagged {
        bail!("Specify at least one flag: --read, --unread, --set-flagged, --clear-flagged");
    }
    if read && unread {
        bail!("Cannot use --read and --unread together");
    }
    if flagged && unflagged {
        bail!("Cannot use --set-flagged and --clear-flagged together");
    }
    Ok(())
}

fn mark_store_ops(read: bool, unread: bool, flagged: bool, unflagged: bool) -> Vec<String> {
    let mut ops = Vec::new();
    if read {
        ops.push("+FLAGS (\\Seen)".to_string());
    }
    if unread {
        ops.push("-FLAGS (\\Seen)".to_string());
    }
    if flagged {
        ops.push("+FLAGS (\\Flagged)".to_string());
    }
    if unflagged {
        ops.push("-FLAGS (\\Flagged)".to_string());
    }
    ops
}

fn mark_action_desc(read: bool, unread: bool, flagged: bool, unflagged: bool) -> String {
    let mut actions = Vec::new();
    if read {
        actions.push("mark read");
    }
    if unread {
        actions.push("mark unread");
    }
    if flagged {
        actions.push("flag");
    }
    if unflagged {
        actions.push("unflag");
    }
    actions.join(" + ")
}

#[derive(serde::Serialize)]
struct MarkReceipt {
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    dry_run: bool,
    flags: Vec<&'static str>,
    matched: usize,
    updated: usize,
    vanished: usize,
    messages: Vec<delete::ActionMessage>,
}

fn mark_flag_names(read: bool, unread: bool, flagged: bool, unflagged: bool) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if read {
        flags.push("read");
    }
    if unread {
        flags.push("unread");
    }
    if flagged {
        flags.push("flagged");
    }
    if unflagged {
        flags.push("unflagged");
    }
    flags
}

fn cmd_mark(
    session: &mut connection::ImapSession,
    args: &MarkArgs,
    default_folder: &str,
    account_name: Option<&str>,
) -> Result<()> {
    validate_mark_flags(args.read, args.unread, args.set_flagged, args.clear_flagged)?;

    let mut criteria = args.filter.to_criteria(args.limit, default_folder);
    criteria.uids = args.uid.clone();
    let sp = display::spinner("Searching...");
    let mut messages = search::search(session, &mut criteria)?;
    sp.finish();
    search::ensure_all_uids_present(&criteria.uids, &messages, &criteria.folder)?;
    if let Some(account) = account_name {
        for msg in &mut messages {
            msg.account = Some(account.to_string());
        }
    }

    let flags = mark_flag_names(args.read, args.unread, args.set_flagged, args.clear_flagged);
    let planned_messages = delete::action_messages(&messages, &criteria.folder);

    if messages.is_empty() {
        if args.json {
            let receipt = MarkReceipt {
                action: "mark",
                account: account_name.map(str::to_string),
                dry_run: args.dry_run,
                flags,
                matched: 0,
                updated: 0,
                vanished: 0,
                messages: Vec::new(),
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize mark receipt as JSON")?
            );
            return Ok(());
        }
        println!("No messages match the criteria.");
        return Ok(());
    }

    if !args.json {
        display::display_messages_with_folder(&messages, criteria.all_folders);
    }

    let action_desc =
        mark_action_desc(args.read, args.unread, args.set_flagged, args.clear_flagged);

    if args.dry_run {
        if args.json {
            let matched = planned_messages.len();
            let receipt = MarkReceipt {
                action: "mark",
                account: account_name.map(str::to_string),
                dry_run: true,
                flags,
                matched,
                updated: 0,
                vanished: 0,
                messages: planned_messages,
            };
            println!(
                "{}",
                serde_json::to_string(&receipt)
                    .context("Failed to serialize mark receipt as JSON")?
            );
            return Ok(());
        }
        println!(
            "Dry run: would {action_desc} {} message(s).",
            messages.len()
        );
        return Ok(());
    }

    if !args.yes {
        let confirm =
            inquire::Confirm::new(&format!("{action_desc} {} message(s)?", messages.len()))
                .with_default(false)
                .prompt()
                .context("Prompt failed (pass --yes to apply or --dry-run to preview)")?;

        if !confirm {
            println!("Aborted.");
            return Ok(());
        }
    }

    let store_ops = mark_store_ops(args.read, args.unread, args.set_flagged, args.clear_flagged);
    // Validate every row's mailbox identity before any mutation.
    let groups = search::group_message_uids(&messages, None)?;

    let sp = display::spinner("Updating flags...");

    let mut total = 0usize;
    let mut acted: std::collections::HashSet<(String, u32)> = std::collections::HashSet::new();
    let mut update_groups = || -> Result<()> {
        for (folder, (uid_validity, uids)) in &groups {
            // `partly` counts messages in the failing batch that already
            // received some, but not all, of the requested flag changes.
            let failed = |total: usize, partly: usize| {
                let partial = if partly > 0 {
                    format!("; {partly} more partly updated")
                } else {
                    String::new()
                };
                format!(
                    "Failed to store flags in '{}' ({total} already updated{partial})",
                    display::sanitize_folder_name(folder)
                )
            };
            let mut mailbox = session
                .select_verified(folder, *uid_validity)
                .with_context(|| failed(total, 0))?;
            for chunk in &search::build_uid_set(uids) {
                let present = mailbox
                    .existing_uids(chunk)
                    .with_context(|| failed(total, 0))?;
                for set in &search::build_uid_set(&present) {
                    let count = search::uid_set_len(set);
                    for (applied, op) in store_ops.iter().enumerate() {
                        let partly = if applied > 0 { count } else { 0 };
                        mailbox
                            .store_flags(set, op)
                            .with_context(|| failed(total, partly))?;
                    }
                    total += count;
                }
                acted.extend(
                    present
                        .into_iter()
                        .map(|uid| (folder.as_str().to_string(), uid)),
                );
            }
        }
        Ok(())
    };
    update_groups()?;
    sp.finish();

    if args.json {
        let matched = planned_messages.len();
        let updated_messages: Vec<delete::ActionMessage> = planned_messages
            .into_iter()
            .filter(|m| acted.contains(&(m.folder.clone(), m.uid)))
            .collect();
        let updated = updated_messages.len();
        let receipt = MarkReceipt {
            action: "mark",
            account: account_name.map(str::to_string),
            dry_run: false,
            flags,
            matched,
            updated,
            vanished: matched.saturating_sub(updated),
            messages: updated_messages,
        };
        println!(
            "{}",
            serde_json::to_string(&receipt).context("Failed to serialize mark receipt as JSON")?
        );
        return Ok(());
    }

    println!("Updated {total} message(s).");
    display::report_vanished(messages.len(), total);
    Ok(())
}

#[derive(Debug, Clone)]
struct CountRow {
    account: Option<String>,
    folder: Option<String>,
    count: usize,
    /// Messages not already counted in an earlier folder of the account.
    /// Differs from `count` only on Gmail, which lists a message once per
    /// label. Totals add these.
    new: usize,
}

/// How many of `uids` (matches in the selected Gmail folder) have a Gmail
/// message ID not in `seen`, which collects them. UIDs without an ID count
/// as new.
fn count_new_gmail_messages(
    mailbox: &mut connection::VerifiedReadMailbox<'_>,
    uids: &std::collections::HashSet<u32>,
    seen: &mut std::collections::HashSet<u64>,
) -> Result<usize> {
    let sorted: Vec<u32> = uids.iter().copied().collect();
    let mut identified = 0;
    let mut new = 0;
    for chunk in search::build_uid_set(&sorted) {
        for (uid, id) in mailbox.gmail_message_ids(&chunk)? {
            if uids.contains(&uid) {
                identified += 1;
                new += usize::from(seen.insert(id));
            }
        }
    }
    Ok(uids.len() - identified + new)
}

fn count_rows_for_account(
    session: &mut connection::ImapSession,
    account: &config::ResolvedAccount,
    args: &CountArgs,
) -> Result<Vec<CountRow>> {
    let default_folder = &account.default_folder;
    let criteria = args.filter.to_criteria(None, default_folder);
    let query = search::build_query(&criteria)?;
    search::ensure_query_supported(session, &query)?;
    let exact_message_id = criteria
        .message_id
        .as_deref()
        .map(|value| search::normalize_message_id_filter(value, "message-id"))
        .transpose()?;

    if criteria.all_folders {
        let folder_names = search::searchable_mailboxes(session)?;

        let mut results = Vec::new();
        let mut seen_gmail_ids = std::collections::HashSet::new();

        for folder in &folder_names {
            let safe_folder = display::sanitize_folder_name(folder);
            let mut mailbox = match session.examine_listed(folder) {
                Ok(mailbox) => mailbox,
                Err(e) => {
                    eprintln!(
                        "Warning: skipping folder '{safe_folder}': {}",
                        display::sanitize_terminal_field(&e.to_string())
                    );
                    continue;
                }
            };
            match mailbox.uid_search(&query) {
                Ok(uids) => {
                    let uids = if let Some(ref expected) = exact_message_id {
                        match search::filter_exact_message_id_uids(
                            &mut mailbox,
                            folder.as_str(),
                            &uids,
                            expected,
                        ) {
                            Ok(filtered) => filtered,
                            Err(e) => {
                                eprintln!(
                                    "Warning: search failed in '{safe_folder}': {}",
                                    display::sanitize_terminal_field(&format!("{e:#}"))
                                );
                                continue;
                            }
                        }
                    } else {
                        uids
                    };
                    let count = uids.len();
                    if count > 0 {
                        let new = if mailbox.has_capability("X-GM-EXT-1") {
                            count_new_gmail_messages(&mut mailbox, &uids, &mut seen_gmail_ids)
                                .unwrap_or_else(|e| {
                                    eprintln!(
                                        "Warning: could not identify Gmail label duplicates in '{safe_folder}': {}",
                                        display::sanitize_terminal_field(&format!("{e:#}"))
                                    );
                                    count
                                })
                        } else {
                            count
                        };
                        results.push(CountRow {
                            account: account.name.clone(),
                            folder: Some(folder.as_str().to_string()),
                            count,
                            new,
                        });
                    }
                }
                Err(e) => {
                    eprintln!(
                        "Warning: search failed in '{safe_folder}': {}",
                        display::sanitize_terminal_field(&format!("{e:#}"))
                    );
                }
            }
        }

        Ok(results)
    } else {
        let (folder, safe_folder) = source_folder(session, &criteria.folder)?;
        let mut mailbox = session
            .examine_source(&folder)
            .with_context(|| format!("Failed to examine '{safe_folder}'"))?;

        let uids = mailbox.uid_search(&query).context("IMAP SEARCH failed")?;
        let uids = if let Some(ref expected) = exact_message_id {
            search::filter_exact_message_id_uids(&mut mailbox, folder.as_str(), &uids, expected)?
        } else {
            uids
        };
        Ok(vec![CountRow {
            account: account.name.clone(),
            folder: Some(folder.into_inner()),
            count: uids.len(),
            new: uids.len(),
        }])
    }
}

fn render_count_json(
    accounts: &[config::ResolvedAccount],
    rows: &[CountRow],
    all_folders: bool,
    include_account: bool,
) -> serde_json::Value {
    let total: usize = rows.iter().map(|row| row.new).sum();

    if !include_account {
        if all_folders {
            let folders: Vec<serde_json::Value> = rows
                .iter()
                .map(|row| {
                    serde_json::json!({
                        "folder": row.folder.as_deref().unwrap_or(""),
                        "count": row.count
                    })
                })
                .collect();
            return serde_json::json!({"folders": folders, "total": total});
        }
        let row = rows.first();
        return serde_json::json!({
            "folder": row.and_then(|r| r.folder.as_deref()).unwrap_or(""),
            "count": row.map(|r| r.count).unwrap_or(0)
        });
    }

    if all_folders {
        let account_values: Vec<serde_json::Value> = accounts
            .iter()
            .map(|account| {
                let account_rows: Vec<&CountRow> = rows
                    .iter()
                    .filter(|row| row.account == account.name)
                    .collect();
                let folders: Vec<serde_json::Value> = account_rows
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "folder": row.folder.as_deref().unwrap_or(""),
                            "count": row.count
                        })
                    })
                    .collect();
                let account_total: usize = account_rows.iter().map(|row| row.new).sum();
                serde_json::json!({
                    "account": account.label(),
                    "folders": folders,
                    "total": account_total
                })
            })
            .collect();
        serde_json::json!({"accounts": account_values, "total": total})
    } else {
        let account_values: Vec<serde_json::Value> = accounts
            .iter()
            .map(|account| {
                let row = rows.iter().find(|row| row.account == account.name);
                serde_json::json!({
                    "account": account.label(),
                    "folder": row
                        .and_then(|r| r.folder.as_deref())
                        .unwrap_or(&account.default_folder),
                    "count": row.map(|r| r.count).unwrap_or(0)
                })
            })
            .collect();
        serde_json::json!({"accounts": account_values, "total": total})
    }
}

fn display_count_json(
    accounts: &[config::ResolvedAccount],
    rows: &[CountRow],
    all_folders: bool,
    include_account: bool,
) {
    println!(
        "{}",
        render_count_json(accounts, rows, all_folders, include_account)
    );
}

fn display_count_text(rows: &[CountRow], all_folders: bool, include_account: bool) {
    let total: usize = rows.iter().map(|row| row.new).sum();

    if !include_account {
        if rows.is_empty() {
            println!("0 message(s) match.");
        } else if all_folders {
            for row in rows {
                println!(
                    "{} message(s) in {}",
                    row.count,
                    display::sanitize_folder_name(row.folder.as_deref().unwrap_or(""))
                );
            }
            if rows.len() > 1 {
                println!("{total} message(s) total");
            }
        } else if let Some(row) = rows.first() {
            println!(
                "{} message(s) in {}",
                row.count,
                display::sanitize_folder_name(row.folder.as_deref().unwrap_or(""))
            );
        }
        return;
    }

    if rows.is_empty() {
        println!("0 message(s) match.");
        return;
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    let mut header = vec!["Account", "Count"];
    if all_folders {
        header.insert(1, "Folder");
    }
    table.set_header(header);

    for row in rows {
        let mut cells = vec![Cell::new(display::sanitize_terminal_field(
            row.account.as_deref().unwrap_or(""),
        ))];
        if all_folders {
            cells.push(Cell::new(display::sanitize_folder_name(
                row.folder.as_deref().unwrap_or(""),
            )));
        }
        cells.push(Cell::new(row.count));
        table.add_row(cells);
    }

    if rows.len() > 1 {
        let mut total_row = vec![Cell::new("Total").fg(Color::Cyan)];
        if all_folders {
            total_row.push(Cell::new("").fg(Color::Cyan));
        }
        total_row.push(Cell::new(total).fg(Color::Cyan));
        table.add_row(total_row);
    }

    println!("{table}");
}

fn cmd_count_accounts(accounts: &[config::ResolvedAccount], args: &CountArgs) -> Result<()> {
    let include_account =
        accounts.len() > 1 || accounts.iter().any(|account| account.name.is_some());
    let mut rows = Vec::new();
    let mut succeeded_accounts = Vec::new();
    let mut failures = Vec::new();

    for account in accounts {
        let result = with_account_session(account, |session| {
            let sp = display::spinner(&format!("Counting {}...", safe_label(account)));
            let result = count_rows_for_account(session, account, args);
            sp.finish();
            result
        });
        match result {
            Ok(mut account_rows) => {
                rows.append(&mut account_rows);
                succeeded_accounts.push(account.clone());
            }
            Err(err) if accounts.len() > 1 && !is_user_abort(&err) => {
                failures.push(format_account_error(account, &err));
            }
            Err(err) => {
                flush_account_failures(&failures);
                return Err(err);
            }
        }
    }

    if accounts.len() > 1 && succeeded_accounts.is_empty() {
        return report_account_failures(&failures, accounts.len());
    }

    if args.json {
        display_count_json(
            &succeeded_accounts,
            &rows,
            args.filter.all_folders,
            include_account,
        );
    } else {
        display_count_text(&rows, args.filter.all_folders, include_account);
    }
    report_account_failures(&failures, accounts.len())
}

fn cmd_search_accounts(accounts: &[config::ResolvedAccount], args: &SearchArgs) -> Result<()> {
    let (messages, failures) = search_accounts(accounts, &args.filter, args.limit)?;
    if args.json {
        display::display_messages_json(&messages);
    } else {
        display::display_messages_with_folder(&messages, args.filter.all_folders);
    }
    report_account_failures(&failures, accounts.len())
}

/// Return `items` in first-seen `requested_uids` order, deduplicating repeats.
fn order_by_uids<T>(items: Vec<T>, requested_uids: &[u32], uid_of: impl Fn(&T) -> u32) -> Vec<T> {
    let mut by_uid: std::collections::HashMap<u32, T> = items
        .into_iter()
        .map(|item| (uid_of(&item), item))
        .collect();
    let mut ordered = Vec::with_capacity(by_uid.len());
    for &uid in requested_uids {
        if let Some(item) = by_uid.remove(&uid) {
            ordered.push(item);
        }
    }
    ordered
}

/// Return `messages` in first-seen `requested_uids` order, deduplicating repeats.
fn order_messages_by_uids(
    messages: Vec<display::MessageRow>,
    requested_uids: &[u32],
) -> Vec<display::MessageRow> {
    order_by_uids(messages, requested_uids, |message| message.uid)
}

/// Verify that every explicitly requested UID has a fetched body in `folder`.
fn ensure_all_uid_bodies_fetched(
    requested: &[u32],
    fetched: &std::collections::HashMap<(String, u32), Vec<u8>>,
    folder: &str,
) -> Result<()> {
    if requested.is_empty() {
        return Ok(());
    }
    let fetched_uids: std::collections::HashSet<u32> = fetched
        .iter()
        .filter(|((fetched_folder, _), _)| fetched_folder == folder)
        .map(|((_, uid), _)| *uid)
        .collect();
    let mut missing: Vec<u32> = requested
        .iter()
        .copied()
        .filter(|uid| !fetched_uids.contains(uid))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "Could not fetch body for UID(s) {list} in '{}'",
            display::sanitize_folder_name(folder)
        );
    }
    Ok(())
}

fn cmd_read_accounts(accounts: &[config::ResolvedAccount], args: &ReadArgs) -> Result<()> {
    let limit = if args.uid.is_empty() {
        args.limit.or(Some(1))
    } else {
        None
    };
    let mut messages = Vec::new();
    let mut defaults = read::DefaultFolderMap::new();
    let mut bodies = read::MessageBodyMap::new();
    let mut succeeded = 0usize;
    let mut failures = Vec::new();

    for account in accounts {
        let result = with_account_session(account, |session| {
            let mut criteria = args.filter.to_criteria(limit, &account.default_folder);
            criteria.uids = args.uid.clone();
            criteria.client_order = accounts.len() > 1;

            let sp = display::spinner(&format!("Searching {}...", safe_label(account)));
            let search_result = search::search(session, &mut criteria);
            sp.finish();
            let mut account_messages = search_result?;
            search::ensure_all_uids_present(&criteria.uids, &account_messages, &criteria.folder)?;
            if !args.uid.is_empty() {
                account_messages = order_messages_by_uids(account_messages, &args.uid);
            }

            tag_messages(&mut account_messages, account);

            let sp = display::spinner(&format!("Fetching from {}...", safe_label(account)));
            let fetch_result =
                read::fetch_message_bodies(session, &account_messages, &criteria.folder);
            sp.finish();
            let fetched = fetch_result?;
            ensure_all_uid_bodies_fetched(&criteria.uids, &fetched, &criteria.folder)?;

            Ok((account_messages, fetched, criteria.folder))
        });

        match result {
            Ok((mut account_messages, fetched, folder)) => {
                for ((folder, uid), body) in fetched {
                    bodies.insert((account.name.clone(), folder, uid), body);
                }
                defaults.insert(account.name.clone(), folder);
                messages.append(&mut account_messages);
                succeeded += 1;
            }
            Err(err) if accounts.len() > 1 && !is_user_abort(&err) => {
                failures.push(format_account_error(account, &err));
            }
            Err(err) => {
                flush_account_failures(&failures);
                return Err(err);
            }
        }
    }

    if accounts.len() > 1 && succeeded == 0 {
        return report_account_failures(&failures, accounts.len());
    }

    if accounts.len() > 1 && args.json {
        messages.sort_by_key(|message| std::cmp::Reverse(message.sort_time()));
        let mut selected: Vec<(Option<String>, String)> = Vec::new();
        let mut failed_accounts: std::collections::HashSet<Option<String>> =
            std::collections::HashSet::new();

        for msg in &messages {
            if limit.is_some_and(|n| selected.len() >= n) {
                break;
            }
            if failed_accounts.contains(&msg.account) {
                continue;
            }
            match read::render_message_json(msg, &defaults, &bodies) {
                Ok(object_json) => selected.push((msg.account.clone(), object_json)),
                Err(err) => {
                    if let Some(acct) = accounts.iter().find(|a| a.name == msg.account) {
                        failures.push(format_account_error(acct, &err));
                    } else {
                        let label =
                            display::sanitize_terminal_field(msg.account.as_deref().unwrap_or(""));
                        failures.push(format!("Account '{label}': {}", render_error(&err)));
                    }
                    selected.retain(|(account, _)| account != &msg.account);
                    failed_accounts.insert(msg.account.clone());
                    succeeded = succeeded.saturating_sub(1);
                }
            }
        }
        if succeeded == 0 {
            return report_account_failures(&failures, accounts.len());
        }
        let objects: Vec<&str> = selected.iter().map(|(_, json)| json.as_str()).collect();
        println!("[{}]", objects.join(","));
        return report_account_failures(&failures, accounts.len());
    }

    if accounts.len() > 1 {
        sort_and_limit_messages(&mut messages, limit);
    }
    if args.json {
        println!(
            "{}",
            read::render_messages_json(&messages, &defaults, &bodies)?
        );
        return report_account_failures(&failures, accounts.len());
    }
    if messages.is_empty() {
        println!("No messages found.");
        return report_account_failures(&failures, accounts.len());
    }

    read::print_messages_with_bodies(&messages, &defaults, &bodies);
    report_account_failures(&failures, accounts.len())
}

#[derive(Debug)]
struct UsageError(anyhow::Error);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for UsageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

fn usage_error(err: anyhow::Error) -> anyhow::Error {
    UsageError(err).into()
}

fn validate_filter_args(filter: &FilterArgs) -> Result<()> {
    if let Some(folder) = &filter.folder {
        search::validate_folder_name(folder)?;
    }
    let criteria = filter.to_criteria(None, "INBOX");
    search::build_query(&criteria)?;
    Ok(())
}

fn validate_cli_usage(cli: &Cli) -> Result<()> {
    reject_all_accounts_if_unsupported(cli).map_err(usage_error)?;
    let check: Result<()> = (|| match &cli.command {
        Commands::Draft(args) => {
            if let Some(folder) = &args.drafts_folder {
                search::validate_folder_name(folder)?;
            }
            Ok(())
        }
        Commands::Reply(args) => {
            if let Some(folder) = &args.folder {
                search::validate_folder_name(folder)?;
            }
            if let Some(folder) = &args.drafts_folder {
                search::validate_folder_name(folder)?;
            }
            Ok(())
        }
        Commands::Attachments(args) => {
            if args.json && args.save {
                validate_json_output_dir(args.output_dir.as_deref())?;
            }
            if let Some(folder) = &args.folder {
                search::validate_folder_name(folder)?;
            }
            Ok(())
        }
        Commands::Search(args) => validate_filter_args(&args.filter),
        Commands::Read(args) => validate_filter_args(&args.filter),
        Commands::Delete(args) => {
            if args.json && !args.yes && !args.dry_run {
                bail!("--json requires --yes or --dry-run");
            }
            validate_filter_args(&args.filter)?;
            if let Some(folder) = &args.trash_folder {
                search::validate_folder_name(folder)?;
            }
            Ok(())
        }
        Commands::Move(args) => {
            if args.json && !args.yes && !args.dry_run {
                bail!("--json requires --yes or --dry-run");
            }
            validate_filter_args(&args.filter)?;
            search::validate_folder_name(&args.dest)?;
            Ok(())
        }
        Commands::Export(args) => {
            if args.json && !args.yes && !args.dry_run {
                bail!("--json requires --yes or --dry-run");
            }
            if args.json {
                validate_json_output_dir(args.output_dir.as_deref())?;
            }
            validate_filter_args(&args.filter)
        }
        Commands::Mark(args) => {
            if args.json && !args.yes && !args.dry_run {
                bail!("--json requires --yes or --dry-run");
            }
            validate_filter_args(&args.filter)
        }
        Commands::Count(args) => validate_filter_args(&args.filter),
        Commands::Folder(args) => match &args.command {
            FolderCommands::Create(create) => search::validate_folder_name(&create.name),
        },
        Commands::Quota(_)
        | Commands::Status(_)
        | Commands::Completions { .. }
        | Commands::Manpage => Ok(()),
    })();
    check.map_err(usage_error)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", render_error(&error));
            if error.downcast_ref::<UsageError>().is_some() {
                std::process::ExitCode::from(2)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

/// Error chains can carry server- or message-controlled text; render them
/// as one inert terminal line.
fn render_error(error: &anyhow::Error) -> String {
    display::sanitize_terminal_field(&format!("{error:#}"))
}

fn run() -> Result<()> {
    let matches = Cli::command().get_matches();
    let user_explicit = matches.value_source("user") == Some(ValueSource::CommandLine);
    let tls_explicit = matches.value_source("tls") == Some(ValueSource::CommandLine);
    let cli = Cli::from_arg_matches(&matches)?;

    // Handle commands that don't need an IMAP connection
    match &cli.command {
        Commands::Completions { shell } => {
            clap_complete::generate(
                *shell,
                &mut Cli::command(),
                "slashmail",
                &mut std::io::stdout(),
            );
            return Ok(());
        }
        Commands::Manpage => {
            clap_mangen::Man::new(Cli::command()).render(&mut std::io::stdout())?;
            return Ok(());
        }
        _ => {}
    }

    validate_cli_usage(&cli)?;

    // Load config: --no-config > explicit --config path > default location > empty
    let cfg = if cli.no_config {
        config::Config::default()
    } else {
        let cfg = config::Config::load(cli.config.as_deref())?;
        if let Some(config_path) = cli.config.clone().or_else(config::Config::default_path) {
            load_config_dotenv(&config_path)?;
        }
        cfg
    };

    let selector = if cli.all_accounts {
        config::AccountSelector::All
    } else if let Some(name) = cli.account.as_deref() {
        config::AccountSelector::Named(name)
    } else {
        config::AccountSelector::Default
    };
    let overrides = config::ConnectionOverrides {
        host: cli.host.clone(),
        port: cli.port,
        tls: if tls_explicit { Some(cli.tls) } else { None },
        user: cli.user.clone(),
        user_explicit,
        timeout: cli.timeout,
    };
    let accounts = cfg.resolve_accounts(selector, &overrides)?;

    let result = match &cli.command {
        Commands::Draft(args) => cmd_draft(&accounts[0], args),
        Commands::Reply(args) => cmd_reply(&accounts[0], args),
        Commands::Attachments(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| {
                cmd_attachments(
                    session,
                    args,
                    &account.default_folder,
                    account.name.as_deref(),
                )
            })
        }
        Commands::Search(args) => cmd_search_accounts(&accounts, args),
        Commands::Read(args) => cmd_read_accounts(&accounts, args),
        Commands::Delete(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| {
                let mut criteria = args.filter.to_criteria(args.limit, &account.default_folder);
                criteria.uids = args.uid.clone();
                let trash = args
                    .trash_folder
                    .as_deref()
                    .unwrap_or(&account.trash_folder);
                if let Some(receipt) = delete::search_and_move_with_receipt(
                    session,
                    &mut criteria,
                    trash,
                    "delete",
                    args.yes,
                    args.dry_run,
                    args.json,
                    account.name.as_deref(),
                )? {
                    println!(
                        "{}",
                        serde_json::to_string(&receipt)
                            .context("Failed to serialize delete receipt as JSON")?
                    );
                }
                Ok(())
            })
        }
        Commands::Move(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| {
                let mut criteria = args.filter.to_criteria(args.limit, &account.default_folder);
                criteria.uids = args.uid.clone();
                if let Some(receipt) = delete::search_and_move_with_options(
                    session,
                    &mut criteria,
                    &args.dest,
                    delete::MoveOptions {
                        action: "move",
                        yes: args.yes,
                        dry_run: args.dry_run,
                        json: args.json,
                        create_dest: args.create_dest,
                        account_name: account.name.as_deref(),
                    },
                )? {
                    println!(
                        "{}",
                        serde_json::to_string(&receipt)
                            .context("Failed to serialize move receipt as JSON")?
                    );
                }
                Ok(())
            })
        }
        Commands::Export(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| {
                cmd_export(
                    session,
                    args,
                    &account.default_folder,
                    account.name.as_deref(),
                )
            })
        }
        Commands::Mark(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| {
                cmd_mark(
                    session,
                    args,
                    &account.default_folder,
                    account.name.as_deref(),
                )
            })
        }
        Commands::Count(args) => cmd_count_accounts(&accounts, args),
        Commands::Quota(args) => cmd_quota_accounts(&accounts, args.json),
        Commands::Status(args) => cmd_status_accounts(&accounts, args.json),
        Commands::Folder(args) => {
            let account = &accounts[0];
            with_account_session(account, |session| match &args.command {
                FolderCommands::Create(create) => {
                    cmd_folder_create(session, create, account.name.as_deref())
                }
            })
        }
        Commands::Completions { .. } | Commands::Manpage => unreachable!(),
    };

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Duration;

    fn draft_account() -> config::ResolvedAccount {
        config::ResolvedAccount {
            name: Some("work".to_string()),
            host: "imap.example.com".to_string(),
            port: 993,
            tls: true,
            user: "login".to_string(),
            pass_env: Some("WORK_PASS".to_string()),
            timeout_secs: None,
            sender: Some("Me <me@example.com>".to_string()),
            drafts_folder: None,
            draft_format: draft::BodyFormat::Plain,
            trash_folder: "Trash".to_string(),
            default_folder: "INBOX".to_string(),
        }
    }

    #[test]
    fn config_dotenv_loads_password_without_overriding_process_environment() {
        const LOADED: &str = "SLASHMAIL_TEST_DOTENV_LOADED_8F31";
        const EXISTING: &str = "SLASHMAIL_TEST_DOTENV_EXISTING_8F31";
        struct RestoreEnvironment {
            values: [(&'static str, Option<std::ffi::OsString>); 2],
        }

        impl Drop for RestoreEnvironment {
            fn drop(&mut self) {
                for (name, value) in &self.values {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }

        let _restore = RestoreEnvironment {
            values: [
                (LOADED, std::env::var_os(LOADED)),
                (EXISTING, std::env::var_os(EXISTING)),
            ],
        };
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.toml");

        std::env::remove_var(LOADED);
        std::env::set_var(EXISTING, "process");
        std::fs::write(
            directory.path().join(".env"),
            format!("{LOADED}=from-file\n{EXISTING}=from-file\n"),
        )
        .unwrap();

        load_config_dotenv(&config_path).unwrap();

        assert_eq!(std::env::var(LOADED).unwrap(), "from-file");
        assert_eq!(std::env::var(EXISTING).unwrap(), "process");
    }

    struct MustNotRead;

    impl Read for MustNotRead {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            panic!("stdin was read before credentials were resolved")
        }
    }

    #[test]
    fn draft_clap_accepts_repeated_single_mailbox_flags() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "draft",
            "--to",
            "one@example.com",
            "--to",
            "\"Two, Person\" <two@example.com>",
            "--cc",
            "cc@example.com",
            "--bcc",
            "bcc@example.com",
            "--subject",
            "Hello",
            "--html",
            "--drafts-folder",
            "Nested/Drafts",
        ])
        .unwrap();
        let Commands::Draft(args) = cli.command else {
            panic!("expected draft command")
        };
        assert_eq!(args.to.len(), 2);
        assert_eq!(args.cc, ["cc@example.com"]);
        assert_eq!(args.bcc, ["bcc@example.com"]);
        assert!(args.html);
        assert_eq!(args.drafts_folder.as_deref(), Some("Nested/Drafts"));
    }

    #[test]
    fn draft_body_format_prefers_flags_over_config() {
        use draft::BodyFormat::{Html, Plain};
        assert_eq!(draft_body_format(true, false, Plain), Html);
        assert_eq!(draft_body_format(false, true, Html), Plain);
        assert_eq!(draft_body_format(false, false, Html), Html);
        assert_eq!(draft_body_format(false, false, Plain), Plain);
    }

    #[test]
    fn draft_clap_rejects_html_with_plain() {
        assert!(Cli::try_parse_from([
            "slashmail",
            "draft",
            "--to",
            "a@example.com",
            "--subject",
            "Hi",
            "--html",
            "--plain",
        ])
        .is_err());
        assert!(Cli::try_parse_from(["slashmail", "reply", "--html", "--plain", "4"]).is_err());
        assert!(Cli::try_parse_from(["slashmail", "reply", "--plain", "4"]).is_ok());
    }

    #[test]
    fn draft_and_reply_clap_preserve_attachment_order_and_spaces() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "draft",
            "--to",
            "one@example.com",
            "--attach",
            "first report.pdf",
            "--attach",
            "images/second image.PNG",
        ])
        .unwrap();
        let Commands::Draft(args) = cli.command else {
            panic!("expected draft command")
        };
        assert_eq!(
            args.attach,
            [
                PathBuf::from("first report.pdf"),
                PathBuf::from("images/second image.PNG"),
            ]
        );

        let cli = Cli::try_parse_from([
            "slashmail",
            "reply",
            "42",
            "--attach",
            "first report.pdf",
            "--attach",
            "images/second image.PNG",
        ])
        .unwrap();
        let Commands::Reply(args) = cli.command else {
            panic!("expected reply command")
        };
        assert_eq!(
            args.attach,
            [
                PathBuf::from("first report.pdf"),
                PathBuf::from("images/second image.PNG"),
            ]
        );
    }

    #[test]
    fn attachment_loader_keeps_empty_duplicate_and_unicode_files_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("résumé.txt");
        let unknown = directory.path().join("payload.unknown-extension");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&unknown, [0_u8, 255, 17]).unwrap();

        let loaded = load_attachments(&[empty.clone(), unknown.clone(), empty.clone()]).unwrap();

        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].filename, "résumé.txt");
        assert!(loaded[0].bytes.is_empty());
        assert_eq!(
            loaded[0].content_type,
            lettre::message::header::ContentType::parse("text/plain").unwrap()
        );
        assert_eq!(loaded[1].filename, "payload.unknown-extension");
        assert_eq!(loaded[1].bytes, [0, 255, 17]);
        assert_eq!(
            loaded[1].content_type,
            lettre::message::header::ContentType::parse("application/octet-stream").unwrap()
        );
        assert_eq!(loaded[2], loaded[0]);
    }

    #[test]
    fn attachment_loader_infers_uppercase_extension_and_falls_back_without_one() {
        let directory = tempfile::tempdir().unwrap();
        let png = directory.path().join("image.PNG");
        let extensionless = directory.path().join("LICENSE");
        std::fs::write(&png, b"not actually a png").unwrap();
        std::fs::write(&extensionless, b"text").unwrap();

        let loaded = load_attachments(&[png, extensionless]).unwrap();

        assert_eq!(
            loaded[0].content_type,
            lettre::message::header::ContentType::parse("image/png").unwrap()
        );
        assert_eq!(
            loaded[1].content_type,
            lettre::message::header::ContentType::parse("application/octet-stream").unwrap()
        );
    }

    #[test]
    fn invalid_attachment_fails_after_credentials_but_before_stdin() {
        let account = draft_account();
        let missing = PathBuf::from("missing-attachment.txt");

        let error = match prepare_draft_with(
            &account,
            &[missing],
            |_| Some("secret".to_string()),
            MustNotRead,
        ) {
            Err(error) => error,
            Ok(_) => panic!("missing attachment should fail"),
        };

        assert!(error.to_string().contains("missing-attachment.txt"));
    }

    #[test]
    fn credential_failure_precedes_attachment_access() {
        let account = draft_account();
        let error = match prepare_draft_with(
            &account,
            &[PathBuf::from("missing-attachment.txt")],
            |_| None,
            MustNotRead,
        ) {
            Err(error) => error,
            Ok(_) => panic!("missing credentials should fail"),
        };

        assert!(error.to_string().contains("password environment"));
        assert!(!error.to_string().contains("missing-attachment.txt"));
    }

    #[test]
    fn attachment_names_reject_controls_bidi_and_line_separators_safely() {
        for name in [
            "escape\u{1b}[31m.txt",
            "looks-like-txt\u{202e}fdp",
            "multiline\u{2028}name.txt",
            "paragraph\u{2029}name.txt",
        ] {
            let error = load_attachments(&[PathBuf::from(name)]).unwrap_err();
            let rendered = error.to_string();
            assert!(rendered.contains("disallowed basename"));
            assert!(!rendered.chars().any(char::is_control));
            assert!(!rendered.contains('\u{202e}'));
            assert!(!rendered.contains('\u{2028}'));
            assert!(!rendered.contains('\u{2029}'));
            assert!(!rendered.contains("attachment contents"));
        }
    }

    #[test]
    fn directory_is_rejected_as_a_non_regular_attachment() {
        let directory = tempfile::tempdir().unwrap();
        let error = load_attachments(&[directory.path().to_path_buf()]).unwrap_err();
        // Windows refuses to open a directory as a file; Unix opens it and
        // the regular-file check rejects it.
        if cfg!(unix) {
            assert!(error.to_string().contains("not a regular file"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_uses_caller_basename_and_rejects_dangling_or_directory_targets() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("resolved-secret-name.bin");
        let alias = directory.path().join("public-name.dat");
        std::fs::write(&target, [1_u8, 2, 3]).unwrap();
        symlink(&target, &alias).unwrap();

        let loaded = load_attachments(std::slice::from_ref(&alias)).unwrap();
        assert_eq!(loaded[0].filename, "public-name.dat");
        assert_eq!(loaded[0].bytes, [1, 2, 3]);

        let dangling = directory.path().join("dangling.txt");
        symlink(directory.path().join("does-not-exist"), &dangling).unwrap();
        assert!(load_attachments(&[dangling]).is_err());

        let directory_alias = directory.path().join("directory.txt");
        symlink(directory.path(), &directory_alias).unwrap();
        let error = load_attachments(&[directory_alias]).unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_unicode_attachment_basename_is_rejected() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(OsString::from_vec(vec![b'a', 0xff]));
        std::fs::write(&path, b"data").unwrap();
        let error = load_attachments(&[path]).unwrap_err();
        assert!(error.to_string().contains("valid Unicode basename"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_attachment_is_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("private.txt");
        std::fs::write(&path, b"private attachment bytes").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = load_attachments(std::slice::from_ref(&path));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert!(!result
            .unwrap_err()
            .to_string()
            .contains("private attachment bytes"));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_rejected_without_waiting_for_a_writer() {
        use std::process::Command;
        use std::sync::mpsc;

        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("pipe.dat");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            sender.send(load_attachments(&[fifo])).unwrap();
        });

        let result = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("FIFO validation blocked waiting for a writer");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));
    }

    #[test]
    fn reply_clap_has_only_the_confirmed_override_surface() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "reply",
            "42",
            "--folder",
            "Archive",
            "--sender-only",
            "--to",
            "alice@example.com",
            "--to",
            "Bob <bob@example.com>",
            "--cc",
            "carol@example.com",
            "--cc",
            "dave@example.com",
            "--bcc",
            "me@example.com",
            "--bcc",
            "archive@example.com",
            "--html",
            "--no-quote",
            "--drafts-folder",
            "Drafts",
        ])
        .unwrap();
        let Commands::Reply(args) = cli.command else {
            panic!("expected reply command")
        };
        assert_eq!(args.uid, 42);
        assert_eq!(args.folder.as_deref(), Some("Archive"));
        assert!(args.sender_only);
        assert_eq!(args.to, ["alice@example.com", "Bob <bob@example.com>"]);
        assert_eq!(args.cc, ["carol@example.com", "dave@example.com"]);
        assert_eq!(args.bcc, ["me@example.com", "archive@example.com"]);
        assert!(args.html);
        assert!(args.no_quote);
        assert!(
            Cli::try_parse_from(["slashmail", "reply", "42", "--subject", "override"]).is_err()
        );
        assert!(Cli::try_parse_from(["slashmail", "reply", "0"]).is_err());

        // Recipient flags are all optional on reply.
        let bare = Cli::try_parse_from(["slashmail", "reply", "42"]).unwrap();
        let Commands::Reply(bare_args) = bare.command else {
            panic!("expected reply command")
        };
        assert!(!bare_args.sender_only);
        assert!(bare_args.to.is_empty());
        assert!(bare_args.cc.is_empty());
        assert!(bare_args.bcc.is_empty());
    }

    #[test]
    fn draft_and_reply_reject_all_accounts() {
        for command in [
            vec![
                "slashmail",
                "--all-accounts",
                "draft",
                "--to",
                "to@example.com",
            ],
            vec!["slashmail", "--all-accounts", "reply", "42"],
        ] {
            let cli = Cli::try_parse_from(command).unwrap();
            assert!(reject_all_accounts_if_unsupported(&cli).is_err());
        }
    }

    #[test]
    fn missing_or_empty_draft_credential_fails_before_stdin_read() {
        let account = draft_account();
        assert!(read_draft_body_with(&account, |_| None, MustNotRead).is_err());
        assert!(read_draft_body_with(&account, |_| Some(String::new()), MustNotRead).is_err());
    }

    #[test]
    fn draft_transport_requires_tls_before_stdin_for_remote_hosts() {
        let mut account = draft_account();
        account.tls = false;
        let error = read_draft_body_with(&account, |_| Some("secret".to_string()), MustNotRead)
            .err()
            .expect("remote plaintext draft should fail");
        assert!(error.to_string().contains("require TLS"));

        account.host = "127.0.0.1".to_string();
        let (_, body) =
            read_draft_body_with(&account, |_| Some("secret".to_string()), b"body".as_slice())
                .unwrap();
        assert_eq!(body, "body");
    }

    #[test]
    fn draft_body_preserves_unicode_and_uses_configured_environment_name() {
        let account = draft_account();
        let body = "Héllo 世界\nSecond line";
        let mut requested = String::new();
        let (credential, read) = read_draft_body_with(
            &account,
            |name| {
                requested = name.to_string();
                Some("secret".to_string())
            },
            body.as_bytes(),
        )
        .unwrap();
        assert_eq!(requested, "WORK_PASS");
        assert_eq!(credential.expose(), "secret");
        assert_eq!(read, body);
    }

    #[test]
    fn legacy_draft_credential_uses_slashmail_pass() {
        let mut account = draft_account();
        account.name = None;
        account.pass_env = None;
        account.user = "me@example.com".to_string();
        let mut requested = String::new();
        let credential = draft_credential_with(&account, |name| {
            requested = name.to_string();
            Some("secret".to_string())
        })
        .unwrap();
        assert_eq!(requested, "SLASHMAIL_PASS");
        assert_eq!(credential.expose(), "secret");
    }

    #[test]
    fn named_draft_account_requires_pass_env() {
        let mut account = draft_account();
        account.pass_env = None;
        assert!(draft_credential_with(&account, |_| Some("secret".to_string())).is_err());
    }

    #[test]
    fn sender_adaptation_prefers_config_and_requires_a_typed_fallback() {
        let account = draft_account();
        assert_eq!(
            draft_sender(&account).unwrap().email.to_string(),
            "me@example.com"
        );

        let mut fallback = account.clone();
        fallback.sender = None;
        fallback.user = "fallback@example.com".to_string();
        assert_eq!(
            draft_sender(&fallback).unwrap().email.to_string(),
            "fallback@example.com"
        );

        fallback.user = "not-a-mailbox".to_string();
        assert!(draft_sender(&fallback).is_err());
    }

    #[test]
    fn draft_failures_do_not_echo_credentials_body_or_mime() {
        let account = draft_account();
        let credential_error = read_draft_body_with(&account, |_| None, "private body".as_bytes())
            .err()
            .expect("missing credentials should fail");
        let rendered = credential_error.to_string();
        assert!(!rendered.contains("private body"));
        assert!(!rendered.contains("super-secret-password"));

        let composed = draft::compose_new_draft(draft::NewDraftInput {
            sender: draft::parse_mailbox("me@example.com", "sender").unwrap(),
            to: vec![draft::parse_mailbox("you@example.com", "To").unwrap()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Sensitive subject".to_string(),
            body: "private body".to_string(),
            format: draft::BodyFormat::Plain,
        })
        .unwrap();
        for outcome in [
            draft::SaveOutcome::SavedUidUnresolved,
            draft::SaveOutcome::Unknown,
        ] {
            let error =
                report_save_outcome(outcome, &account, "Drafts", &composed, false).unwrap_err();
            let rendered = error.to_string();
            assert!(!rendered.contains("private body"));
            assert!(!rendered.contains("Content-Type"));
            assert!(!rendered.contains("super-secret-password"));
        }
    }

    #[test]
    fn mark_clap_separates_flag_filter_from_flag_action() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "mark",
            "--all-folders",
            "--from",
            "billing@",
            "--subject",
            "invoice",
            "--since",
            "3m",
            "--unseen",
            "--set-flagged",
        ])
        .unwrap();
        let Commands::Mark(args) = cli.command else {
            panic!("expected mark command")
        };
        assert!(args.filter.all_folders);
        assert!(args.filter.unseen);
        assert!(!args.filter.flagged);
        assert!(args.set_flagged);
        assert!(!args.clear_flagged);
    }

    #[test]
    fn validate_mark_flags_no_flags() {
        assert!(validate_mark_flags(false, false, false, false).is_err());
    }

    #[test]
    fn validate_mark_flags_read_and_unread() {
        assert!(validate_mark_flags(true, true, false, false).is_err());
    }

    #[test]
    fn validate_mark_flags_flagged_and_unflagged() {
        assert!(validate_mark_flags(false, false, true, true).is_err());
    }

    #[test]
    fn validate_mark_flags_single_flag() {
        assert!(validate_mark_flags(true, false, false, false).is_ok());
        assert!(validate_mark_flags(false, true, false, false).is_ok());
        assert!(validate_mark_flags(false, false, true, false).is_ok());
        assert!(validate_mark_flags(false, false, false, true).is_ok());
    }

    #[test]
    fn validate_mark_flags_valid_combo() {
        assert!(validate_mark_flags(true, false, true, false).is_ok());
        assert!(validate_mark_flags(false, true, false, true).is_ok());
        assert!(validate_mark_flags(true, false, false, true).is_ok());
    }

    #[test]
    fn mark_store_ops_read() {
        assert_eq!(
            mark_store_ops(true, false, false, false),
            vec!["+FLAGS (\\Seen)"]
        );
    }

    #[test]
    fn mark_store_ops_unread() {
        assert_eq!(
            mark_store_ops(false, true, false, false),
            vec!["-FLAGS (\\Seen)"]
        );
    }

    #[test]
    fn mark_store_ops_flagged() {
        assert_eq!(
            mark_store_ops(false, false, true, false),
            vec!["+FLAGS (\\Flagged)"]
        );
    }

    #[test]
    fn mark_store_ops_unflagged() {
        assert_eq!(
            mark_store_ops(false, false, false, true),
            vec!["-FLAGS (\\Flagged)"]
        );
    }

    #[test]
    fn mark_store_ops_combo() {
        let ops = mark_store_ops(true, false, true, false);
        assert_eq!(ops, vec!["+FLAGS (\\Seen)", "+FLAGS (\\Flagged)"]);
    }

    #[test]
    fn mark_action_desc_single() {
        assert_eq!(mark_action_desc(true, false, false, false), "mark read");
        assert_eq!(mark_action_desc(false, true, false, false), "mark unread");
        assert_eq!(mark_action_desc(false, false, true, false), "flag");
        assert_eq!(mark_action_desc(false, false, false, true), "unflag");
    }

    #[test]
    fn mark_action_desc_combo() {
        assert_eq!(
            mark_action_desc(true, false, true, false),
            "mark read + flag"
        );
    }

    #[test]
    fn attachments_clap_defaults_to_listing_one_positive_uid() {
        let cli = Cli::try_parse_from(["slashmail", "attachments", "42"]).unwrap();
        let Commands::Attachments(args) = cli.command else {
            panic!("expected attachments command")
        };
        assert_eq!(args.uid, 42);
        assert!(args.folder.is_none());
        assert!(!args.json);
        assert!(!args.save);
        assert!(args.part.is_empty());
        assert!(args.output_dir.is_none());
        assert!(!args.force);
    }

    #[test]
    fn attachments_clap_accepts_folder_and_ordered_canonical_parts() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "attachments",
            "--folder",
            "Archive",
            "--save",
            "--part",
            "2.1",
            "--part",
            "1",
            "--output-dir",
            "saved files",
            "--force",
            "42",
        ])
        .unwrap();
        let Commands::Attachments(args) = cli.command else {
            panic!("expected attachments command")
        };
        assert_eq!(args.uid, 42);
        assert_eq!(args.folder.as_deref(), Some("Archive"));
        assert!(args.save);
        assert_eq!(
            args.part
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["2.1", "1"]
        );
        assert_eq!(args.output_dir.as_deref(), Some(Path::new("saved files")));
        assert!(args.force);
    }

    #[test]
    fn attachments_clap_enforces_conflicts_and_save_only_flags() {
        let cli =
            Cli::try_parse_from(["slashmail", "attachments", "--json", "--save", "42"]).unwrap();
        let Commands::Attachments(args) = cli.command else {
            panic!("expected attachments command")
        };
        assert!(args.json);
        assert!(args.save);
        assert!(!args.dry_run);

        let cli = Cli::try_parse_from([
            "slashmail",
            "attachments",
            "--json",
            "--save",
            "--dry-run",
            "42",
        ])
        .unwrap();
        let Commands::Attachments(args) = cli.command else {
            panic!("expected attachments command")
        };
        assert!(args.json);
        assert!(args.save);
        assert!(args.dry_run);

        for flag in ["--part", "--output-dir"] {
            assert!(
                Cli::try_parse_from(["slashmail", "attachments", flag, "1", "42"]).is_err(),
                "{flag}"
            );
        }
        assert!(Cli::try_parse_from(["slashmail", "attachments", "--force", "42"]).is_err());
        assert!(Cli::try_parse_from(["slashmail", "attachments", "--dry-run", "42"]).is_err());
        assert!(
            Cli::try_parse_from(["slashmail", "attachments", "--json", "--dry-run", "42"]).is_err()
        );
    }

    #[test]
    fn attachments_clap_rejects_zero_and_noncanonical_parts() {
        assert!(Cli::try_parse_from(["slashmail", "attachments", "0"]).is_err());
        for invalid in ["0", "01", "1.0", "1..2", "+1", " 1"] {
            assert!(Cli::try_parse_from([
                "slashmail",
                "attachments",
                "--save",
                "--part",
                invalid,
                "42"
            ])
            .is_err());
        }
    }

    #[test]
    fn attachments_rejects_all_accounts() {
        let cli =
            Cli::try_parse_from(["slashmail", "--all-accounts", "attachments", "42"]).unwrap();
        assert!(reject_all_accounts_if_unsupported(&cli).is_err());
    }

    #[test]
    fn read_uid_selects_one_folder_in_one_account() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "read",
            "--uid",
            "42",
            "--uid",
            "7",
            "-f",
            "Archive",
        ])
        .unwrap();
        let Commands::Read(args) = &cli.command else {
            panic!("expected read command")
        };
        assert_eq!(args.uid, vec![42, 7]);
        assert!(reject_all_accounts_if_unsupported(&cli).is_ok());

        let all =
            Cli::try_parse_from(["slashmail", "--all-accounts", "read", "--uid", "42"]).unwrap();
        assert!(reject_all_accounts_if_unsupported(&all).is_err());
        let all = Cli::try_parse_from(["slashmail", "--all-accounts", "read"]).unwrap();
        assert!(reject_all_accounts_if_unsupported(&all).is_ok());
    }

    #[test]
    fn order_by_uids_preserves_first_seen_order_and_deduplicates() {
        let ordered = order_by_uids(vec![12, 8, 5], &[5, 12, 5, 8], |&uid| uid);
        assert_eq!(ordered, vec![5, 12, 8]);
    }

    #[test]
    fn ensure_all_uid_bodies_fetched_reports_sorted_deduplicated_missing_uids() {
        let mut fetched = std::collections::HashMap::new();
        fetched.insert(("INBOX".to_string(), 5), b"body 5".to_vec());
        fetched.insert(("Archive".to_string(), 8), b"other folder".to_vec());

        assert!(ensure_all_uid_bodies_fetched(&[], &fetched, "INBOX").is_ok());
        assert!(ensure_all_uid_bodies_fetched(&[5, 5], &fetched, "INBOX").is_ok());

        let err = ensure_all_uid_bodies_fetched(&[12, 5, 8, 12], &fetched, "INBOX")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Could not fetch body for UID(s) 8, 12 in 'INBOX'");

        let err = ensure_all_uid_bodies_fetched(&[7], &fetched, "Caf&AOk-")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Could not fetch body for UID(s) 7 in 'Café'");

        let err = ensure_all_uid_bodies_fetched(&[7], &fetched, "Bad\x1b[31mName")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Could not fetch body for UID(s) 7 in 'BadName'");
    }

    #[test]
    fn mark_clap_requires_action_and_rejects_conflicting_flags() {
        assert!(Cli::try_parse_from(["slashmail", "mark"]).is_err());
        assert!(Cli::try_parse_from(["slashmail", "mark", "--read", "--unread"]).is_err());
        assert!(
            Cli::try_parse_from(["slashmail", "mark", "--set-flagged", "--clear-flagged"]).is_err()
        );
        assert!(Cli::try_parse_from(["slashmail", "mark", "--read", "--set-flagged"]).is_ok());
        assert!(Cli::try_parse_from(["slashmail", "mark", "--unread", "--clear-flagged"]).is_ok());
        assert!(Cli::try_parse_from(["slashmail", "mark", "--read", "--clear-flagged"]).is_ok());
    }

    #[test]
    fn cli_no_config_conflicts_with_config_and_parses_json_and_dry_run_flags() {
        let cli = Cli::try_parse_from(["slashmail", "--no-config", "status", "--json"]).unwrap();
        assert!(cli.no_config);
        let Commands::Status(args) = cli.command else {
            panic!("expected status command")
        };
        assert!(args.json);

        let cli = Cli::try_parse_from(["slashmail", "quota", "--json"]).unwrap();
        let Commands::Quota(args) = cli.command else {
            panic!("expected quota command")
        };
        assert!(args.json);

        assert!(Cli::try_parse_from([
            "slashmail",
            "--config",
            "config.toml",
            "--no-config",
            "status"
        ])
        .is_err());

        let cli =
            Cli::try_parse_from(["slashmail", "attachments", "--save", "--dry-run", "42"]).unwrap();
        let Commands::Attachments(args) = cli.command else {
            panic!("expected attachments command")
        };
        assert!(args.dry_run);
        assert!(Cli::try_parse_from(["slashmail", "attachments", "--dry-run", "42"]).is_err());
        assert!(
            Cli::try_parse_from(["slashmail", "attachments", "--json", "--dry-run", "42"]).is_err()
        );
    }

    #[test]
    fn render_count_json_includes_folder_in_named_single_folder_mode() {
        let work = draft_account();
        let rows = vec![CountRow {
            account: Some("work".to_string()),
            folder: Some("Sent".to_string()),
            count: 7,
            new: 7,
        }];
        let json = render_count_json(std::slice::from_ref(&work), &rows, false, true);
        assert_eq!(
            json,
            serde_json::json!({
                "accounts": [{
                    "account": "work",
                    "folder": "Sent",
                    "count": 7
                }],
                "total": 7
            })
        );

        let legacy_rows = vec![CountRow {
            account: None,
            folder: Some("INBOX".to_string()),
            count: 3,
            new: 3,
        }];
        assert_eq!(
            render_count_json(&[], &legacy_rows, false, false),
            serde_json::json!({"folder": "INBOX", "count": 3})
        );
    }

    #[test]
    fn format_account_error_deduplicates_prefix_and_sanitizes_controls() {
        let mut account = draft_account();
        account.name = Some("a\x1b[31m1".to_string());

        let already_prefixed = anyhow::anyhow!("Account 'a1': login failed\x1b[0m");
        assert_eq!(
            format_account_error(&account, &already_prefixed),
            "Account 'a1': login failed"
        );

        let unwrapped = anyhow::anyhow!("mailbox missing\r\nextra");
        assert_eq!(
            format_account_error(&account, &unwrapped),
            "Account 'a1': mailbox missing  extra"
        );
    }

    #[test]
    fn is_user_abort_matches_inquire_interrupt_and_cancel_only() {
        let interrupted =
            anyhow::Error::new(inquire::InquireError::OperationInterrupted).context("prompt");
        assert!(is_user_abort(&interrupted));

        let canceled =
            anyhow::Error::new(inquire::InquireError::OperationCanceled).context("prompt");
        assert!(is_user_abort(&canceled));

        let not_tty = anyhow::Error::new(inquire::InquireError::NotTTY).context("prompt");
        assert!(!is_user_abort(&not_tty));

        let io_err = anyhow::Error::new(inquire::InquireError::IO(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "eof",
        )))
        .context("prompt");
        assert!(!is_user_abort(&io_err));

        assert!(!is_user_abort(&anyhow::anyhow!("IMAP login failed")));
    }

    #[test]
    fn timeout_flag_parses_globally_and_rejects_out_of_range() {
        let cli = Cli::try_parse_from(["slashmail", "--timeout", "1", "status"]).unwrap();
        assert_eq!(cli.timeout, Some(1));

        let cli = Cli::try_parse_from(["slashmail", "search", "--timeout", "120"]).unwrap();
        assert_eq!(cli.timeout, Some(120));

        assert!(Cli::try_parse_from(["slashmail", "--timeout", "0", "status"]).is_err());
        assert!(Cli::try_parse_from(["slashmail", "--timeout", "86401", "status"]).is_err());
    }

    #[test]
    fn render_count_json_omits_failed_accounts_when_passed_succeeded_slice() {
        let work = draft_account();
        let single_rows = vec![CountRow {
            account: Some("work".to_string()),
            folder: Some("INBOX".to_string()),
            count: 4,
            new: 4,
        }];
        assert_eq!(
            render_count_json(std::slice::from_ref(&work), &single_rows, false, true),
            serde_json::json!({
                "accounts": [{
                    "account": "work",
                    "folder": "INBOX",
                    "count": 4
                }],
                "total": 4
            })
        );

        let all_folder_rows = vec![
            CountRow {
                account: Some("work".to_string()),
                folder: Some("INBOX".to_string()),
                count: 4,
                new: 4,
            },
            CountRow {
                account: Some("work".to_string()),
                folder: Some("Projects".to_string()),
                count: 2,
                new: 2,
            },
        ];
        assert_eq!(
            render_count_json(std::slice::from_ref(&work), &all_folder_rows, true, true),
            serde_json::json!({
                "accounts": [{
                    "account": "work",
                    "folders": [
                        {"folder": "INBOX", "count": 4},
                        {"folder": "Projects", "count": 2}
                    ],
                    "total": 6
                }],
                "total": 6
            })
        );
    }

    #[test]
    fn render_status_and_quota_json_preserve_optional_account_and_nulls() {
        let status_json = render_status_json(&[
            StatusRow {
                account: None,
                folder: "INBOX".to_string(),
                messages: Some(10),
                unseen: None,
                recent: Some(1),
            },
            StatusRow {
                account: Some("work".to_string()),
                folder: "Sent".to_string(),
                messages: Some(2),
                unseen: Some(0),
                recent: Some(0),
            },
        ])
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                {"folder": "INBOX", "messages": 10, "unseen": null, "recent": 1},
                {"account": "work", "folder": "Sent", "messages": 2, "unseen": 0, "recent": 0}
            ])
        );

        let quota_json = render_quota_json(&[
            QuotaRow {
                account: None,
                resource: "STORAGE".to_string(),
                used: 100,
                limit: 1000,
            },
            QuotaRow {
                account: Some("work".to_string()),
                resource: "MESSAGE".to_string(),
                used: 50,
                limit: 500,
            },
        ])
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&quota_json).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                {"resource": "STORAGE", "used": 100, "limit": 1000},
                {"account": "work", "resource": "MESSAGE", "used": 50, "limit": 500}
            ])
        );
    }

    #[test]
    fn validate_cli_usage_rejects_bad_usage_as_usage_error() {
        for args in [
            vec!["slashmail", "--all-accounts", "delete", "--yes"],
            vec!["slashmail", "search", "--since", "bad-date"],
            vec!["slashmail", "search", "--before", "2025-13-01"],
            vec!["slashmail", "search", "--larger", "not-a-size"],
            vec!["slashmail", "search", "--smaller", ""],
            vec!["slashmail", "search", "--subject", "  "],
            vec!["slashmail", "count", "-f", "INBOX\r\n"],
            vec!["slashmail", "move", "--dest", "Archive\x1b", "--yes"],
            vec!["slashmail", "delete", "--trash-folder", ""],
            vec![
                "slashmail",
                "draft",
                "--to",
                "a@b.com",
                "--drafts-folder",
                "Drafts\n",
            ],
            vec!["slashmail", "reply", "4", "--folder", "INBOX\x00"],
            vec!["slashmail", "attachments", "4", "--folder", "INBOX\x07"],
            vec!["slashmail", "search", "--message-id", ""],
            vec!["slashmail", "search", "--message-id", "<>"],
            vec!["slashmail", "search", "--message-id", "<unclosed"],
            vec!["slashmail", "search", "--message-id", "a b@c"],
            vec!["slashmail", "search", "--message-id", "id\r\n"],
            vec!["slashmail", "search", "--thread", ""],
            vec!["slashmail", "search", "--thread", "<>"],
            vec!["slashmail", "search", "--thread", "<<a@b>>"],
            vec!["slashmail", "search", "--thread", "a b@c"],
            vec!["slashmail", "count", "--thread", "id\0"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            let err = validate_cli_usage(&cli).unwrap_err();
            assert!(err.downcast_ref::<UsageError>().is_some(), "{args:?}");
        }
        for args in [
            vec!["slashmail", "delete", "--json"],
            vec!["slashmail", "move", "--dest", "Archive", "--json"],
            vec!["slashmail", "mark", "--read", "--json"],
            vec!["slashmail", "export", "--json"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            let err = validate_cli_usage(&cli).unwrap_err();
            assert!(err.downcast_ref::<UsageError>().is_some(), "{args:?}");
            assert!(
                err.to_string()
                    .contains("--json requires --yes or --dry-run"),
                "{args:?}: {err}"
            );
        }
        for args in [
            vec!["slashmail", "delete", "--json", "--yes"],
            vec!["slashmail", "delete", "--json", "--dry-run"],
            vec!["slashmail", "delete", "--json", "--yes", "--dry-run"],
            vec!["slashmail", "move", "--dest", "Archive", "--json", "--yes"],
            vec![
                "slashmail",
                "move",
                "--dest",
                "Archive",
                "--json",
                "--dry-run",
            ],
            vec![
                "slashmail",
                "move",
                "--dest",
                "Archive",
                "--json",
                "--yes",
                "--dry-run",
            ],
            vec!["slashmail", "mark", "--read", "--json", "--yes"],
            vec!["slashmail", "mark", "--read", "--json", "--dry-run"],
            vec![
                "slashmail",
                "mark",
                "--read",
                "--json",
                "--yes",
                "--dry-run",
            ],
            vec!["slashmail", "export", "--json", "--yes"],
            vec!["slashmail", "export", "--json", "--dry-run"],
            vec!["slashmail", "export", "--json", "--yes", "--dry-run"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(validate_cli_usage(&cli).is_ok(), "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_cli_usage_rejects_non_utf8_output_dir_only_with_json() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let bad = OsString::from_vec(vec![b'o', b'u', b't', 0xff]);
        let make = |parts: &[&str]| -> Vec<OsString> {
            let mut v: Vec<OsString> = parts.iter().map(OsString::from).collect();
            v.push(bad.clone());
            v
        };

        for args in [
            make(&["slashmail", "export", "--yes", "--json", "-o"]),
            make(&["slashmail", "export", "--dry-run", "--json", "-o"]),
            make(&["slashmail", "attachments", "1", "--save", "--json", "-o"]),
            make(&[
                "slashmail",
                "attachments",
                "1",
                "--save",
                "--dry-run",
                "--json",
                "-o",
            ]),
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            let err = validate_cli_usage(&cli).unwrap_err();
            assert!(err.downcast_ref::<UsageError>().is_some(), "{args:?}");
            assert!(err.to_string().contains("UTF-8"), "{args:?}: {err}");
        }

        for args in [
            make(&["slashmail", "export", "--yes", "-o"]),
            make(&["slashmail", "attachments", "1", "--save", "-o"]),
        ] {
            let cli = Cli::try_parse_from(&args).unwrap();
            assert!(validate_cli_usage(&cli).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn folder_create_and_move_create_dest_clap_and_usage_validation() {
        let cli = Cli::try_parse_from([
            "slashmail",
            "folder",
            "create",
            "Projects/2026",
            "--if-not-exists",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        let Commands::Folder(folder) = &cli.command else {
            panic!("expected folder command");
        };
        let FolderCommands::Create(args) = &folder.command;
        assert_eq!(args.name, "Projects/2026");
        assert!(args.if_not_exists);
        assert!(args.dry_run);
        assert!(args.json);
        assert!(validate_cli_usage(&cli).is_ok());

        for bad in [
            vec!["slashmail", "folder", "create", ""],
            vec!["slashmail", "folder", "create", "Bad\r\nName"],
            vec!["slashmail", "--all-accounts", "folder", "create", "Archive"],
        ] {
            let cli = Cli::try_parse_from(&bad).unwrap();
            let err = validate_cli_usage(&cli).unwrap_err();
            assert!(err.downcast_ref::<UsageError>().is_some(), "{bad:?}");
        }

        let cli = Cli::try_parse_from([
            "slashmail",
            "move",
            "--dest",
            "New",
            "--create-dest",
            "--yes",
        ])
        .unwrap();
        let Commands::Move(args) = cli.command else {
            panic!("expected move command");
        };
        assert!(args.create_dest);
    }

    #[cfg(unix)]
    #[test]
    fn dotenv_security_warning_flags_symlinks_and_loose_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "SLASHMAIL_PASS=secret\n").unwrap();

        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(dotenv_security_warning(&dotenv).unwrap(), None);

        std::fs::set_permissions(&dotenv, std::fs::Permissions::from_mode(0o644)).unwrap();
        let warn = dotenv_security_warning(&dotenv).unwrap().unwrap();
        assert!(warn.contains("chmod 600"));

        let link = dir.path().join(".env.link");
        symlink(&dotenv, &link).unwrap();
        let warn = dotenv_security_warning(&link).unwrap().unwrap();
        assert!(warn.contains("symlink"));
    }

    #[test]
    fn missing_password_prompt_context_names_expected_env_var() {
        let work = draft_account();
        assert!(missing_password_prompt_context(&work).contains("WORK_PASS"));

        let mut legacy = work.clone();
        legacy.name = None;
        legacy.pass_env = None;
        assert!(missing_password_prompt_context(&legacy).contains("SLASHMAIL_PASS"));

        let mut no_env = work;
        no_env.pass_env = None;
        assert!(missing_password_prompt_context(&no_env).contains("pass_env"));
    }

    #[test]
    fn bulk_commands_accept_repeatable_uid_with_folder_and_reject_zero_or_conflicts() {
        let bases: [&[&str]; 5] = [
            &["slashmail", "read"],
            &["slashmail", "delete"],
            &["slashmail", "move", "--dest", "Archive"],
            &["slashmail", "mark", "--read"],
            &["slashmail", "export"],
        ];

        // Repeatable --uid with --folder parses cleanly on all five commands.
        for base in bases {
            let mut argv: Vec<&str> = base.to_vec();
            argv.extend(["--uid", "101", "--uid", "102", "-f", "Archive"]);
            let cli = Cli::try_parse_from(&argv).unwrap();
            match cli.command {
                Commands::Read(args) => {
                    assert_eq!(args.uid, [101, 102]);
                    assert_eq!(args.filter.folder.as_deref(), Some("Archive"));
                }
                Commands::Delete(args) => {
                    assert_eq!(args.uid, [101, 102]);
                    assert_eq!(args.filter.folder.as_deref(), Some("Archive"));
                }
                Commands::Move(args) => {
                    assert_eq!(args.uid, [101, 102]);
                    assert_eq!(args.filter.folder.as_deref(), Some("Archive"));
                }
                Commands::Mark(args) => {
                    assert_eq!(args.uid, [101, 102]);
                    assert_eq!(args.filter.folder.as_deref(), Some("Archive"));
                }
                Commands::Export(args) => {
                    assert_eq!(args.uid, [101, 102]);
                    assert_eq!(args.filter.folder.as_deref(), Some("Archive"));
                }
                _ => unreachable!(),
            }

            // --uid 0 is rejected at parse time.
            let mut zero: Vec<&str> = base.to_vec();
            zero.extend(["--uid", "0"]);
            assert!(Cli::try_parse_from(&zero).is_err(), "{zero:?}");

            // --uid conflicts at parse time with --all-folders, --limit/-n, and every FilterArgs flag.
            let conflicting: [&[&str]; 22] = [
                &["--all-folders"],
                &["--limit", "1"],
                &["-n", "1"],
                &["--subject", "hi"],
                &["--from", "a@b.com"],
                &["--to", "a@b.com"],
                &["--cc", "a@b.com"],
                &["--body", "hi"],
                &["--text", "hi"],
                &["--seen"],
                &["--unseen"],
                &["--since", "7d"],
                &["--before", "2026-01-01"],
                &["--larger", "1K"],
                &["--smaller", "1M"],
                &["--flagged"],
                &["--unflagged"],
                &["--answered"],
                &["--unanswered"],
                &["--draft"],
                &["--message-id", "a@b.com"],
                &["--thread", "a@b.com"],
            ];
            for extra in conflicting {
                let mut bad: Vec<&str> = base.to_vec();
                bad.extend(["--uid", "1"]);
                bad.extend_from_slice(extra);
                assert!(
                    Cli::try_parse_from(&bad).is_err(),
                    "expected conflict for {bad:?}"
                );
            }
        }
    }

    #[test]
    fn answered_and_unanswered_conflict_at_parse_time() {
        assert!(Cli::try_parse_from(["slashmail", "search", "--unanswered"]).is_ok());
        assert!(
            Cli::try_parse_from(["slashmail", "search", "--answered", "--unanswered"]).is_err()
        );
        assert!(Cli::try_parse_from(["slashmail", "count", "--answered", "--unanswered"]).is_err());
    }

    #[test]
    fn spinner_guard_clears_without_panic() {
        let sp = display::spinner("Working...");
        sp.finish();
        let _dropped = display::spinner("Dropped early...");
    }
}
