#![cfg(feature = "integration-tests")]

use std::io::Write;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;
use std::{path::Path, process::Command};

use lettre::message::header::{self, ContentType};
use lettre::message::{Attachment, Body, MultiPart, SinglePart};
use lettre::transport::smtp::client::Tls;
use lettre::{Message, SmtpTransport, Transport};
use mailparse::MailHeaderMap;

use slashmail::connection::{self, ImapSession};
use slashmail::delete;
use slashmail::draft::{AppendAttempt, DraftMailboxSession};
use slashmail::export;
use slashmail::read;
use slashmail::search::{self, SearchCriteria};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn smtp_port() -> u16 {
    std::env::var("GREENMAIL_SMTP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3025)
}

fn imap_port() -> u16 {
    std::env::var("GREENMAIL_IMAP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3143)
}

fn unique_user() -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("test_{}_{}", n, std::process::id())
}

fn user_email(user: &str) -> String {
    format!("{user}@localhost")
}

fn send_email(to: &str, subject: &str, body: &str) {
    send_email_from("sender@localhost", to, subject, body);
}

fn send_email_from(from: &str, to: &str, subject: &str, body: &str) {
    let to_addr = user_email(to);
    let email = Message::builder()
        .from(from.parse().unwrap())
        .to(to_addr.parse().unwrap())
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .unwrap();

    send_test_message(&email);
}

fn send_email_with_cc(from: &str, to: &str, cc: &str, subject: &str, body: &str) {
    let to_addr = user_email(to);
    let cc_addr = user_email(cc);
    let email = Message::builder()
        .from(from.parse().unwrap())
        .to(to_addr.parse().unwrap())
        .cc(cc_addr.parse().unwrap())
        .subject(subject)
        .message_id(None)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .unwrap();

    send_test_message(&email);
}

fn send_email_with_cc_and_attachment(
    from: &str,
    to: &str,
    cc: &str,
    subject: &str,
    body: &str,
    filename: &str,
    bytes: &[u8],
) {
    let to_addr = user_email(to);
    let cc_addr = user_email(cc);
    let email = Message::builder()
        .from(from.parse().unwrap())
        .to(to_addr.parse().unwrap())
        .cc(cc_addr.parse().unwrap())
        .subject(subject)
        .message_id(None)
        .multipart(
            MultiPart::mixed()
                .singlepart(SinglePart::plain(body.to_string()))
                .singlepart(Attachment::new(filename.to_string()).body(
                    bytes.to_vec(),
                    ContentType::parse("application/octet-stream").unwrap(),
                )),
        )
        .unwrap();

    send_test_message(&email);
}

fn send_email_with_attachments(to: &str, subject: &str, body: &str, attachments: &[(&str, &[u8])]) {
    let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(body.to_string()));
    for (filename, bytes) in attachments {
        let body =
            Body::new_with_encoding((*bytes).to_vec(), header::ContentTransferEncoding::Base64)
                .unwrap();
        multipart = multipart.singlepart(Attachment::new((*filename).to_string()).body(
            body,
            ContentType::parse("application/octet-stream").unwrap(),
        ));
    }
    let email = Message::builder()
        .from("sender@localhost".parse().unwrap())
        .to(user_email(to).parse().unwrap())
        .subject(subject)
        .multipart(multipart)
        .unwrap();
    send_test_message(&email);
}

fn send_test_message(email: &Message) {
    let mailer = SmtpTransport::builder_dangerous("127.0.0.1")
        .port(smtp_port())
        .tls(Tls::None)
        .build();

    mailer.send(email).unwrap();
}

fn imap_connect(user: &str) -> ImapSession {
    // GreenMail auto-creates accounts; login with full email, password = email
    let email = user_email(user);
    connection::connect("127.0.0.1", imap_port(), false, &email, &email).unwrap()
}

fn default_criteria(folder: &str) -> SearchCriteria {
    SearchCriteria {
        folder: folder.to_string(),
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

fn wait_for_delivery(user: &str, expected: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut session = imap_connect(user);
    loop {
        let uids = session.test_select_and_search_all("INBOX").unwrap();
        if uids.len() >= expected {
            session.logout().unwrap();
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {expected} message(s) for {user} (got {})",
            uids.len()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn has_flag(flags: &[String], expected: &str) -> bool {
    flags.iter().any(|flag| flag.eq_ignore_ascii_case(expected))
}

fn slashmail_bin() -> String {
    std::env::var("CARGO_BIN_EXE_slashmail").unwrap_or_else(|_| {
        let mut path = std::env::current_exe().unwrap();
        path.pop();
        if path.ends_with("deps") {
            path.pop();
        }
        path.push("slashmail");
        path.to_string_lossy().into_owned()
    })
}

fn write_multi_account_config(path: &Path, accounts: &[(&str, &str)]) {
    write_multi_account_config_with_port(path, accounts, imap_port());
}

fn write_multi_account_config_with_port(path: &Path, accounts: &[(&str, &str)], port: u16) {
    let mut config = String::from("default_account = \"personal\"\n\n");
    for (name, user) in accounts {
        let email = user_email(user);
        config.push_str(&format!(
            "[[accounts]]\nname = \"{name}\"\nhost = \"127.0.0.1\"\nport = {}\ntls = false\nuser = \"{email}\"\npass_env = \"SLASHMAIL_{}_PASS\"\ndefault_folder = \"INBOX\"\n\n",
            port,
            name.to_uppercase()
        ));
    }
    std::fs::write(path, config).unwrap();
}

fn slashmail_cmd(config_path: &Path, accounts: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(slashmail_bin());
    cmd.arg("--config").arg(config_path);
    for (name, user) in accounts {
        cmd.env(
            format!("SLASHMAIL_{}_PASS", name.to_uppercase()),
            user_email(user),
        );
    }
    cmd
}

fn assert_cmd_success(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn output_with_stdin(mut command: Command, input: &str) -> std::process::Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn create_drafts_folder(user: &str) {
    let mut session = imap_connect(user);
    session.test_create_mailbox("Drafts").unwrap();
    session.logout().unwrap();
}

fn only_message_in(session: &mut ImapSession, folder: &str) -> (u32, Vec<u8>, Vec<String>) {
    let uids = session.test_select_and_search_all(folder).unwrap();
    assert_eq!(uids.len(), 1, "expected one message in {folder}");
    let uid = *uids.iter().next().unwrap();
    let (body, flags) = session
        .test_select_and_fetch_body_and_flags(folder, uid)
        .unwrap();
    (uid, body, flags)
}

/// Convert days since Unix epoch to (year, month, day). Simple civil calendar math.
fn epoch_days_to_ymd(days: u64) -> (u64, u64, u64) {
    // Algorithm from http://howardhinnant.github.io/date_algorithms.html
    let z = days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[test]
fn connect_and_logout() {
    let user = unique_user();
    let mut session = imap_connect(&user);
    session.logout().unwrap();
}

#[test]
fn cli_saves_plain_draft_with_headers_flag_and_no_delivery() {
    let owner = unique_user();
    let recipient = unique_user();
    let cc = unique_user();
    let bcc = unique_user();
    for user in [&recipient, &cc, &bcc] {
        let mut session = imap_connect(user);
        session.logout().unwrap();
    }
    create_drafts_folder(&owner);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command.args([
        "--account",
        "personal",
        "draft",
        "--to",
        &user_email(&recipient),
        "--cc",
        &user_email(&cc),
        "--bcc",
        &user_email(&bcc),
        "--subject",
        "Stored plain draft",
        "--drafts-folder",
        "Drafts",
    ]);
    let output = output_with_stdin(command, "Héllo from stdin\nSecond line");
    let stdout = assert_cmd_success(output);
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.contains("Draft saved: Account=personal | Folder=Drafts | UID="));
    assert!(stdout.contains("Subject=Stored plain draft"));

    let mut owner_session = imap_connect(&owner);
    let (_uid, raw, flags) = only_message_in(&mut owner_session, "Drafts");
    assert!(flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Draft")));
    let parsed = mailparse::parse_mail(&raw).unwrap();
    assert_eq!(
        parsed.headers.get_first_value("From").as_deref(),
        Some(user_email(&owner).as_str())
    );
    assert_eq!(
        parsed.headers.get_first_value("Subject").as_deref(),
        Some("Stored plain draft")
    );
    assert!(parsed
        .headers
        .get_first_value("To")
        .unwrap()
        .contains(&user_email(&recipient)));
    assert!(parsed
        .headers
        .get_first_value("Cc")
        .unwrap()
        .contains(&user_email(&cc)));
    assert!(parsed
        .headers
        .get_first_value("Bcc")
        .unwrap()
        .contains(&user_email(&bcc)));
    assert_eq!(parsed.ctype.mimetype, "text/plain");
    assert_eq!(
        parsed
            .get_body()
            .unwrap()
            .replace("\r\n", "\n")
            .trim_end()
            .to_string(),
        "Héllo from stdin\nSecond line"
    );
    assert!(parsed.headers.get_first_value("Message-ID").is_some());
    owner_session.logout().unwrap();

    for user in [&recipient, &cc, &bcc] {
        let mut session = imap_connect(user);
        assert!(
            session
                .test_select_and_search_all("INBOX")
                .unwrap()
                .is_empty(),
            "APPEND must not deliver mail to {user}"
        );
        session.logout().unwrap();
    }
}

#[test]
fn cli_saves_html_draft_as_html_without_delivery() {
    let owner = unique_user();
    let recipient = unique_user();
    let mut recipient_session = imap_connect(&recipient);
    recipient_session.logout().unwrap();
    create_drafts_folder(&owner);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command.args([
        "--account",
        "personal",
        "draft",
        "--to",
        &user_email(&recipient),
        "--html",
        "--drafts-folder",
        "Drafts",
    ]);
    let output = output_with_stdin(command, "<p>Héllo <strong>HTML</strong></p>");
    assert_cmd_success(output);

    let mut session = imap_connect(&owner);
    let (_, raw, flags) = only_message_in(&mut session, "Drafts");
    assert!(flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Draft")));
    let parsed = mailparse::parse_mail(&raw).unwrap();
    assert_eq!(parsed.ctype.mimetype, "text/html");
    assert_eq!(
        parsed.get_body().unwrap().trim_end(),
        "<p>Héllo <strong>HTML</strong></p>"
    );
    session.logout().unwrap();

    let mut recipient_session = imap_connect(&recipient);
    assert!(recipient_session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .is_empty());
    recipient_session.logout().unwrap();
}

#[test]
fn cli_draft_uses_configured_html_format_and_plain_flag_overrides_it() {
    let owner = unique_user();
    let recipient = unique_user();
    let mut recipient_session = imap_connect(&recipient);
    recipient_session.logout().unwrap();
    create_drafts_folder(&owner);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let written = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("draft_format = \"html\"\n{written}")).unwrap();

    let save_draft = |extra: &[&str], body: &str| {
        let mut command = slashmail_cmd(&config, &accounts);
        command
            .args(["--account", "personal", "draft", "--to"])
            .arg(user_email(&recipient))
            .args(["--drafts-folder", "Drafts"])
            .args(extra);
        assert_cmd_success(output_with_stdin(command, body));
    };

    save_draft(&[], "<p>Configured <strong>HTML</strong></p>");
    let mut session = imap_connect(&owner);
    let (first_uid, raw, _) = only_message_in(&mut session, "Drafts");
    let parsed = mailparse::parse_mail(&raw).unwrap();
    assert_eq!(parsed.ctype.mimetype, "text/html");

    save_draft(&["--plain"], "Plain override");
    let second_uid = session
        .test_select_and_search_all("Drafts")
        .unwrap()
        .into_iter()
        .find(|uid| *uid != first_uid)
        .expect("second draft saved");
    let (body, _) = session
        .test_select_and_fetch_body_and_flags("Drafts", second_uid)
        .unwrap();
    let parsed = mailparse::parse_mail(&body).unwrap();
    assert_eq!(parsed.ctype.mimetype, "text/plain");
    session.logout().unwrap();
}

#[test]
fn cli_saves_draft_with_ordered_attachments_without_delivery() {
    let owner = unique_user();
    let recipient = unique_user();
    let mut recipient_session = imap_connect(&recipient);
    recipient_session.logout().unwrap();
    create_drafts_folder(&owner);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let binary_path = tmp.path().join("résumé.bin");
    let empty_path = tmp.path().join("empty.unknownext");
    let binary_bytes = b"\0binary\xffpayload\x80";
    std::fs::write(&binary_path, binary_bytes).unwrap();
    std::fs::write(&empty_path, []).unwrap();

    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command
        .args([
            "--account",
            "personal",
            "draft",
            "--to",
            &user_email(&recipient),
            "--subject",
            "Stored attached draft",
            "--attach",
        ])
        .arg(&binary_path)
        .arg("--attach")
        .arg(&empty_path)
        .args(["--drafts-folder", "Drafts"]);
    let output = output_with_stdin(command, "Body before attachments");
    let stdout = assert_cmd_success(output);
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.starts_with("Draft saved: Account=personal | Folder=Drafts | UID="));
    assert!(stdout.contains("Subject=Stored attached draft"));
    assert!(!stdout.contains("résumé.bin"));
    assert!(!stdout.contains("empty.unknownext"));

    let mut owner_session = imap_connect(&owner);
    let (_, raw, flags) = only_message_in(&mut owner_session, "Drafts");
    assert!(flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Draft")));
    let parsed = mailparse::parse_mail(&raw).unwrap();
    assert_eq!(parsed.ctype.mimetype, "multipart/mixed");
    assert_eq!(parsed.subparts.len(), 3);

    let body = &parsed.subparts[0];
    assert_eq!(body.ctype.mimetype, "text/plain");
    assert_eq!(
        body.get_body().unwrap().trim_end(),
        "Body before attachments"
    );

    let binary = &parsed.subparts[1];
    let binary_disposition = binary.get_content_disposition();
    assert_eq!(
        binary_disposition.disposition,
        mailparse::DispositionType::Attachment
    );
    assert_eq!(
        binary_disposition
            .params
            .get("filename")
            .map(String::as_str),
        Some("résumé.bin")
    );
    assert_eq!(binary.ctype.mimetype, "application/octet-stream");
    assert_eq!(binary.get_body_raw().unwrap(), binary_bytes);

    let empty = &parsed.subparts[2];
    let empty_disposition = empty.get_content_disposition();
    assert_eq!(
        empty_disposition.disposition,
        mailparse::DispositionType::Attachment
    );
    assert_eq!(
        empty_disposition.params.get("filename").map(String::as_str),
        Some("empty.unknownext")
    );
    assert_eq!(empty.ctype.mimetype, "application/octet-stream");
    assert_eq!(empty.get_body_raw().unwrap(), Vec::<u8>::new());
    owner_session.logout().unwrap();

    let mut recipient_session = imap_connect(&recipient);
    assert!(
        recipient_session
            .test_select_and_search_all("INBOX")
            .unwrap()
            .is_empty(),
        "APPEND must not deliver an attached draft"
    );
    recipient_session.logout().unwrap();
}

#[test]
fn cli_saves_threaded_reply_without_changing_source_state_or_sending() {
    let owner = unique_user();
    let sender = unique_user();
    let cc = unique_user();
    let sender_email = user_email(&sender);
    let mut sender_session = imap_connect(&sender);
    sender_session.logout().unwrap();
    let mut cc_session = imap_connect(&cc);
    cc_session.logout().unwrap();
    send_email_with_cc(&sender_email, &owner, &cc, "Thread topic", "Original body");
    wait_for_delivery(&owner, 1);
    create_drafts_folder(&owner);

    let mut owner_session = imap_connect(&owner);
    let (source_uid, source_raw, source_flags) = only_message_in(&mut owner_session, "INBOX");
    assert!(!source_flags.iter().any(|flag| {
        flag.eq_ignore_ascii_case("\\Seen") || flag.eq_ignore_ascii_case("\\Answered")
    }));
    let source = mailparse::parse_mail(&source_raw).unwrap();
    let source_message_id = source.headers.get_first_value("Message-ID").unwrap();
    owner_session.logout().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command.args([
        "--account",
        "personal",
        "reply",
        &source_uid.to_string(),
        "--folder",
        "INBOX",
        "--drafts-folder",
        "Drafts",
    ]);
    let output = output_with_stdin(command, "My reply");
    let stdout = assert_cmd_success(output);
    assert!(stdout.contains("Subject=Re: Thread topic"));

    let mut owner_session = imap_connect(&owner);
    let (_, reply_raw, reply_flags) = only_message_in(&mut owner_session, "Drafts");
    assert!(reply_flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Draft")));
    let reply = mailparse::parse_mail(&reply_raw).unwrap();
    assert!(reply
        .headers
        .get_first_value("To")
        .unwrap()
        .contains(&sender_email));
    assert!(reply
        .headers
        .get_first_value("Cc")
        .unwrap()
        .contains(&user_email(&cc)));
    assert_eq!(
        reply.headers.get_first_value("In-Reply-To").as_deref(),
        Some(source_message_id.as_str())
    );
    let reply_body = reply.get_body().unwrap();
    assert!(reply_body.contains("My reply"));
    assert!(reply_body.contains("> Original body"));

    let (same_uid, _, source_flags_after) = only_message_in(&mut owner_session, "INBOX");
    assert_eq!(same_uid, source_uid);
    assert!(!source_flags_after.iter().any(|flag| {
        flag.eq_ignore_ascii_case("\\Seen") || flag.eq_ignore_ascii_case("\\Answered")
    }));
    owner_session.logout().unwrap();

    let mut sender_session = imap_connect(&sender);
    assert!(
        sender_session
            .test_select_and_search_all("INBOX")
            .unwrap()
            .is_empty(),
        "saving a reply draft must not deliver it"
    );
    sender_session.logout().unwrap();
}

#[test]
fn cli_saves_attached_reply_without_copying_source_attachments_or_changing_source() {
    let owner = unique_user();
    let sender = unique_user();
    let cc = unique_user();
    let sender_email = user_email(&sender);
    let mut sender_session = imap_connect(&sender);
    sender_session.logout().unwrap();
    let mut cc_session = imap_connect(&cc);
    cc_session.logout().unwrap();
    send_email_with_cc_and_attachment(
        &sender_email,
        &owner,
        &cc,
        "Attached thread",
        "Original attached body",
        "source-secret.bin",
        b"source attachment bytes",
    );
    wait_for_delivery(&owner, 1);
    create_drafts_folder(&owner);

    let mut owner_session = imap_connect(&owner);
    let (source_uid, source_raw, source_flags) = only_message_in(&mut owner_session, "INBOX");
    assert!(!source_flags.iter().any(|flag| {
        flag.eq_ignore_ascii_case("\\Seen") || flag.eq_ignore_ascii_case("\\Answered")
    }));
    let source = mailparse::parse_mail(&source_raw).unwrap();
    let source_message_id = source.headers.get_first_value("Message-ID").unwrap();
    assert_eq!(source.subparts.len(), 2);
    owner_session.logout().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let explicit_path = tmp.path().join("reply-note.txt");
    let explicit_bytes = b"explicit reply attachment";
    std::fs::write(&explicit_path, explicit_bytes).unwrap();
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command
        .args([
            "--account",
            "personal",
            "reply",
            &source_uid.to_string(),
            "--folder",
            "INBOX",
            "--attach",
        ])
        .arg(&explicit_path)
        .args(["--drafts-folder", "Drafts"]);
    let output = output_with_stdin(command, "My attached reply");
    let stdout = assert_cmd_success(output);
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.starts_with("Draft saved: Account=personal | Folder=Drafts | UID="));
    assert!(stdout.contains("Subject=Re: Attached thread"));
    assert!(!stdout.contains("reply-note.txt"));

    let mut owner_session = imap_connect(&owner);
    let (_, reply_raw, reply_flags) = only_message_in(&mut owner_session, "Drafts");
    assert!(reply_flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Draft")));
    let reply = mailparse::parse_mail(&reply_raw).unwrap();
    assert_eq!(reply.ctype.mimetype, "multipart/mixed");
    assert_eq!(
        reply.headers.get_first_value("In-Reply-To").as_deref(),
        Some(source_message_id.as_str())
    );
    assert!(reply
        .headers
        .get_first_value("To")
        .unwrap()
        .contains(&sender_email));
    assert!(reply
        .headers
        .get_first_value("Cc")
        .unwrap()
        .contains(&user_email(&cc)));
    assert_eq!(reply.subparts.len(), 2);
    let reply_body = reply.subparts[0].get_body().unwrap();
    assert!(reply_body.contains("My attached reply"));
    assert!(reply_body.contains("> Original attached body"));
    assert!(!reply_body.contains("source attachment bytes"));

    let explicit = &reply.subparts[1];
    let disposition = explicit.get_content_disposition();
    assert_eq!(
        disposition.disposition,
        mailparse::DispositionType::Attachment
    );
    assert_eq!(
        disposition.params.get("filename").map(String::as_str),
        Some("reply-note.txt")
    );
    assert_eq!(explicit.ctype.mimetype, "text/plain");
    assert_eq!(explicit.get_body_raw().unwrap(), explicit_bytes);
    assert!(!reply_raw
        .windows("source-secret.bin".len())
        .any(|window| window == b"source-secret.bin"));

    let (same_uid, _, source_flags_after) = only_message_in(&mut owner_session, "INBOX");
    assert_eq!(same_uid, source_uid);
    assert!(!source_flags_after.iter().any(|flag| {
        flag.eq_ignore_ascii_case("\\Seen") || flag.eq_ignore_ascii_case("\\Answered")
    }));
    owner_session.logout().unwrap();

    let mut sender_session = imap_connect(&sender);
    assert!(
        sender_session
            .test_select_and_search_all("INBOX")
            .unwrap()
            .is_empty(),
        "saving an attached reply draft must not deliver it to the sender"
    );
    sender_session.logout().unwrap();

    let mut cc_session = imap_connect(&cc);
    assert_eq!(
        cc_session
            .test_select_and_search_all("INBOX")
            .unwrap()
            .len(),
        1,
        "saving an attached reply draft must not deliver another message to Cc"
    );
    cc_session.logout().unwrap();
}

#[test]
fn cli_rejects_invalid_local_attachments_without_creating_drafts() {
    let owner = unique_user();
    let recipient = unique_user();
    create_drafts_folder(&owner);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let missing = tmp.path().join("missing.bin");
    let accounts = [("personal", owner.as_str())];
    write_multi_account_config(&config, &accounts);

    for invalid_path in [&missing, tmp.path()] {
        let mut command = slashmail_cmd(&config, &accounts);
        command
            .args([
                "--account",
                "personal",
                "draft",
                "--to",
                &user_email(&recipient),
                "--attach",
            ])
            .arg(invalid_path)
            .args(["--drafts-folder", "Drafts"])
            .stdin(Stdio::null());
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("attachment") || stderr.contains("Attachment"),
            "expected a contextual attachment error, got: {stderr}"
        );

        let mut owner_session = imap_connect(&owner);
        assert!(
            owner_session
                .test_select_and_search_all("Drafts")
                .unwrap()
                .is_empty(),
            "invalid local attachment must not create a draft"
        );
        owner_session.logout().unwrap();
    }
}

#[test]
fn cli_preflights_every_attachment_before_network_access() {
    let owner = unique_user();
    let recipient = unique_user();
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let valid = tmp.path().join("valid.bin");
    let missing = tmp.path().join("missing.bin");
    std::fs::write(&valid, b"valid bytes").unwrap();

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let unreachable_port = listener.local_addr().unwrap().port();
    drop(listener);

    let accounts = [("personal", owner.as_str())];
    write_multi_account_config_with_port(&config, &accounts, unreachable_port);
    let mut command = slashmail_cmd(&config, &accounts);
    command
        .args([
            "--account",
            "personal",
            "draft",
            "--to",
            &user_email(&recipient),
            "--attach",
        ])
        .arg(&valid)
        .arg("--attach")
        .arg(&missing)
        .stdin(Stdio::null());

    let output = command.output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("missing.bin"),
        "expected the second attachment error before any connection error, got: {stderr}"
    );
}

#[test]
fn search_empty_mailbox() {
    let user = unique_user();
    let mut session = imap_connect(&user);

    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert!(results.is_empty(), "expected empty mailbox");

    session.logout().unwrap();
}

#[test]
fn search_finds_seeded_email() {
    let user = unique_user();
    send_email(&user, "Hello World", "Test body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].subject.contains("Hello World"));
    assert!(results[0].from.contains("sender@localhost"));

    session.logout().unwrap();
}

#[test]
fn cli_search_all_accounts_finds_messages_from_two_accounts() {
    let personal = unique_user();
    let work = unique_user();
    send_email(&personal, "Shared report personal", "personal body");
    send_email(&work, "Shared report work", "work body");
    wait_for_delivery(&personal, 1);
    wait_for_delivery(&work, 1);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", personal.as_str()), ("work", work.as_str())];
    write_multi_account_config(&config, &accounts);

    let output = slashmail_cmd(&config, &accounts)
        .args([
            "search",
            "--all-accounts",
            "--subject",
            "Shared report",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = assert_cmd_success(output);
    let rows: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let rows = rows.as_array().unwrap();

    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|row| row["account"] == "personal" && row["subject"] == "Shared report personal"));
    assert!(rows
        .iter()
        .any(|row| row["account"] == "work" && row["subject"] == "Shared report work"));
}

#[test]
fn cli_count_all_accounts_reports_per_account_totals() {
    let personal = unique_user();
    let work = unique_user();
    send_email(&personal, "Count report personal", "personal body");
    send_email(&work, "Count report work A", "work body");
    send_email(&work, "Count report work B", "work body");
    wait_for_delivery(&personal, 1);
    wait_for_delivery(&work, 2);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", personal.as_str()), ("work", work.as_str())];
    write_multi_account_config(&config, &accounts);

    let output = slashmail_cmd(&config, &accounts)
        .args([
            "count",
            "--all-accounts",
            "--subject",
            "Count report",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = assert_cmd_success(output);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();

    assert_eq!(json["total"], 3);
    let accounts = json["accounts"].as_array().unwrap();
    assert!(accounts
        .iter()
        .any(|account| account["account"] == "personal" && account["count"] == 1));
    assert!(accounts
        .iter()
        .any(|account| account["account"] == "work" && account["count"] == 2));
}

#[test]
fn cli_read_all_accounts_prints_bodies_from_each_account() {
    let personal = unique_user();
    let work = unique_user();
    send_email(
        &personal,
        "Read aggregate personal",
        "personal aggregate body",
    );
    send_email(&work, "Read aggregate work", "work aggregate body");
    wait_for_delivery(&personal, 1);
    wait_for_delivery(&work, 1);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", personal.as_str()), ("work", work.as_str())];
    write_multi_account_config(&config, &accounts);

    let output = slashmail_cmd(&config, &accounts)
        .args([
            "read",
            "--all-accounts",
            "--subject",
            "Read aggregate",
            "-n",
            "2",
        ])
        .output()
        .unwrap();
    let stdout = assert_cmd_success(output);

    assert!(stdout.contains("personal aggregate body"));
    assert!(stdout.contains("work aggregate body"));
}

#[test]
fn search_by_subject() {
    let user = unique_user();
    send_email(&user, "Monthly Report January", "body");
    send_email(&user, "Monthly Report February", "body");
    send_email(&user, "Invoice #42", "body");
    wait_for_delivery(&user, 3);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.subject = Some("Report".to_string());
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 2);

    session.logout().unwrap();
}

#[test]
fn search_by_from() {
    let user = unique_user();
    send_email_from("alice@localhost", &user, "From Alice", "body");
    send_email_from("bob@localhost", &user, "From Bob", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.from = Some("alice@localhost".to_string());
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].from.contains("alice"));

    session.logout().unwrap();
}

#[test]
fn search_by_to() {
    let user = unique_user();
    let user_addr = user_email(&user);
    send_email_from("alice@localhost", &user, "For user", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.to = Some(user_addr);
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].subject.contains("For user"));

    session.logout().unwrap();
}

#[test]
fn search_by_cc() {
    let user = unique_user();
    let cc_user = unique_user();
    send_email_with_cc("alice@localhost", &user, &cc_user, "CC test", "body");
    send_email_from("alice@localhost", &user, "No CC", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.cc = Some(user_email(&cc_user));
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].subject.contains("CC test"));

    session.logout().unwrap();
}

#[test]
fn search_by_seen_and_unseen() {
    let user = unique_user();
    send_email(&user, "Unread msg", "body");
    send_email(&user, "Read msg", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);

    // Clear \Seen on all messages, then set it on just the first UID.
    // Use FLAGS.SILENT to avoid FETCH responses interfering with imap crate state.
    let mut all_uids: Vec<u32> = session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .into_iter()
        .collect();
    all_uids.sort();
    assert_eq!(all_uids.len(), 2);
    let uid_set = all_uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");
    session
        .test_select_and_store_flags("INBOX", &uid_set, "-FLAGS.SILENT (\\Seen)")
        .unwrap();
    session
        .test_select_and_store_flags("INBOX", &all_uids[0].to_string(), "+FLAGS.SILENT (\\Seen)")
        .unwrap();

    let mut criteria = default_criteria("INBOX");
    criteria.unseen = true;
    let unseen_results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(
        unseen_results.len(),
        1,
        "Only the unseen message should match"
    );

    let mut criteria = default_criteria("INBOX");
    criteria.seen = true;
    let seen_results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(seen_results.len(), 1, "Only the seen message should match");

    session.logout().unwrap();
}

#[test]
fn search_with_limit() {
    let user = unique_user();
    for i in 0..5 {
        send_email(&user, &format!("Message {i}"), "body");
    }
    wait_for_delivery(&user, 5);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.limit = Some(2);
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 2);

    session.logout().unwrap();
}

#[test]
fn search_by_larger_and_smaller() {
    let user = unique_user();
    let small_body = "tiny";
    let large_body = "x".repeat(10_000);
    send_email(&user, "Small msg", small_body);
    send_email(&user, "Large msg", &large_body);
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.larger = Some("5K".to_string());
    let larger_results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(
        larger_results.len(),
        1,
        "Only the large message should match"
    );
    assert!(larger_results[0].subject.contains("Large msg"));

    let mut criteria = default_criteria("INBOX");
    criteria.smaller = Some("5K".to_string());
    let smaller_results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(
        smaller_results.len(),
        1,
        "Only the small message should match"
    );
    assert!(smaller_results[0].subject.contains("Small msg"));

    session.logout().unwrap();
}

#[test]
fn search_by_date_range() {
    let user = unique_user();
    send_email(&user, "Recent email", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);

    // SINCE today should find the message
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Convert epoch to YYYY-MM-DD (UTC, good enough for same-day test)
    let days = now / 86400;
    let (year, month, day) = epoch_days_to_ymd(days);
    let today = format!("{year:04}-{month:02}-{day:02}");
    let mut criteria = default_criteria("INBOX");
    criteria.since = Some(today.clone());
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1, "SINCE today should find today's message");

    // BEFORE today should find nothing (BEFORE is exclusive in IMAP)
    let mut criteria = default_criteria("INBOX");
    criteria.before = Some(today);
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(
        results.len(),
        0,
        "BEFORE today should exclude today's message"
    );

    // SINCE a far-future date should find nothing
    let mut criteria = default_criteria("INBOX");
    criteria.since = Some("2099-01-01".to_string());
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 0, "SINCE far future should find nothing");

    session.logout().unwrap();
}

#[test]
fn search_missing_folder_errors() {
    let user = unique_user();
    let mut session = imap_connect(&user);

    let mut criteria = default_criteria("DoesNotExist");
    let result = search::search(&mut session, &mut criteria);
    assert!(result.is_err());
    let err = result.err().unwrap();
    assert!(err.to_string().contains("does not exist"));

    session.logout().unwrap();
}

#[test]
fn delete_moves_to_trash() {
    let user = unique_user();
    send_email(&user, "Delete me 1", "body");
    send_email(&user, "Delete me 2", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Trash").unwrap();

    let mut criteria = default_criteria("INBOX");
    delete::delete(&mut session, &mut criteria, "Trash", true, false).unwrap();

    // Verify INBOX is empty
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(inbox.len(), 0, "INBOX should be empty after delete");

    // Verify messages are in Trash
    let trash = search::search(&mut session, &mut default_criteria("Trash")).unwrap();
    assert_eq!(trash.len(), 2, "Trash should have 2 messages");

    session.logout().unwrap();
}

#[test]
fn delete_dry_run() {
    let user = unique_user();
    send_email(&user, "Keep me 1", "body");
    send_email(&user, "Keep me 2", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Trash").unwrap();

    let mut criteria = default_criteria("INBOX");
    delete::delete(&mut session, &mut criteria, "Trash", true, true).unwrap();

    // Messages should still be in INBOX
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(
        inbox.len(),
        2,
        "INBOX should still have 2 messages after dry run"
    );

    session.logout().unwrap();
}

#[test]
fn move_to_folder() {
    let user = unique_user();
    send_email(&user, "Move me", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    let mut criteria = default_criteria("INBOX");
    delete::search_and_move(&mut session, &mut criteria, "Archive", true, false).unwrap();

    // Verify INBOX is empty
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(inbox.len(), 0, "INBOX should be empty after move");

    // Verify message is in Archive
    let archive = search::search(&mut session, &mut default_criteria("Archive")).unwrap();
    assert_eq!(archive.len(), 1, "Archive should have 1 message");

    session.logout().unwrap();
}

#[test]
fn count_via_uid_search() {
    let user = unique_user();
    for i in 0..3 {
        send_email(&user, &format!("Count test {i}"), "body");
    }
    wait_for_delivery(&user, 3);

    let mut session = imap_connect(&user);

    let criteria = default_criteria("INBOX");
    let query = search::build_query(&criteria).unwrap();
    let uids = session.test_select_and_search("INBOX", &query).unwrap();

    assert_eq!(uids.len(), 3);

    session.logout().unwrap();
}

#[test]
fn status_command() {
    let user = unique_user();
    send_email(&user, "Status one", "body");
    send_email(&user, "Status two", "body");
    wait_for_delivery(&user, 2);
    let mut session = imap_connect(&user);
    // GreenMail does not escape quotes or backslashes in LIST responses;
    // tests/scripted_cli.rs covers those names.
    let special = "Projects (2024)";
    session.test_create_mailbox(special).unwrap();

    let names: Vec<String> = session
        .list_all()
        .unwrap()
        .into_iter()
        .map(|mailbox| mailbox.name)
        .collect();
    assert!(names.contains(&"INBOX".to_string()), "{names:?}");
    assert!(names.contains(&special.to_string()), "{names:?}");

    let inbox = session.status_counts("INBOX").unwrap();
    assert_eq!(inbox.messages, Some(2));
    assert_eq!(inbox.unseen, Some(2));
    assert_eq!(session.status_counts(special).unwrap().messages, Some(0));

    session.logout().unwrap();
}

// --- Export tests ---

#[test]
fn export_creates_eml_files() {
    let user = unique_user();
    send_email(&user, "Export Test", "export body content");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let messages = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(messages.len(), 1);

    let temp_dir = tempfile::tempdir().unwrap();
    let (exported, skipped) =
        export::export_messages(&mut session, &messages, "INBOX", temp_dir.path(), false).unwrap();

    assert_eq!(exported, 1);
    assert_eq!(skipped, 0);

    // Verify .eml file exists and contains expected content
    let entries: Vec<_> = std::fs::read_dir(temp_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].path().extension().unwrap() == "eml");

    let content = std::fs::read_to_string(entries[0].path()).unwrap();
    assert!(content.contains("Export Test"));

    session.logout().unwrap();
}

#[test]
fn export_multiple_folders_uid_collision() {
    let user = unique_user();
    send_email(&user, "Inbox export msg", "inbox body");
    send_email(&user, "Archive export msg", "archive body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    // Move one message to Archive
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    let archive_msg = results
        .iter()
        .find(|m| m.subject.contains("Archive export"))
        .unwrap();
    let uid_set = archive_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Archive")
        .unwrap();

    // Search all folders to get messages from both INBOX and Archive
    let mut all_criteria = default_criteria("INBOX");
    all_criteria.all_folders = true;
    let all_messages = search::search(&mut session, &mut all_criteria).unwrap();
    assert_eq!(all_messages.len(), 2);

    let temp_dir = tempfile::tempdir().unwrap();

    // Export all — both messages should be exported even if UIDs collide
    let (exported, skipped) =
        export::export_messages(&mut session, &all_messages, "INBOX", temp_dir.path(), false)
            .unwrap();

    assert_eq!(
        exported + skipped,
        2,
        "All messages should be accounted for"
    );

    // Count actual .eml files on disk — folder-prefixed filenames prevent UID collisions
    let entries: Vec<_> = std::fs::read_dir(temp_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "eml"))
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "Both messages should exist as separate files"
    );
    session.logout().unwrap();
}

// --- Folder validation tests ---

#[test]
fn move_to_nonexistent_folder_fails() {
    let user = unique_user();
    send_email(&user, "Move fail test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");

    let result = delete::search_and_move(
        &mut session,
        &mut criteria,
        "NonExistentFolder",
        true,
        false,
    );
    assert!(result.is_err());
    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("does not exist"),
        "Error should mention folder does not exist, got: {err_msg}"
    );

    // Messages should still be in INBOX
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(inbox.len(), 1, "Message should still be in INBOX");

    session.logout().unwrap();
}

#[test]
fn delete_to_nonexistent_trash_fails() {
    let user = unique_user();
    send_email(&user, "Delete fail test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");

    // Don't create Trash folder — should fail
    let result = delete::delete(&mut session, &mut criteria, "Trash", true, false);
    assert!(result.is_err());

    // Messages should still be in INBOX
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(inbox.len(), 1, "Message should still be in INBOX");

    session.logout().unwrap();
}

#[test]
fn resolve_folder_returns_error_for_missing_folder() {
    let user = unique_user();
    send_email(&user, "Folder check test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let result = search::resolve_folder(&mut session, "NoSuchFolder");
    assert!(result.is_err());
    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("does not exist"),
        "Expected 'does not exist' message, got: {err_msg}"
    );

    session.logout().unwrap();
}

#[test]
fn resolve_folder_returns_the_listed_name() {
    let user = unique_user();
    send_email(&user, "Subfolder check test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    assert_eq!(
        search::resolve_folder(&mut session, "Archive").unwrap(),
        "Archive"
    );
    assert_eq!(
        search::resolve_folder(&mut session, "inbox").unwrap(),
        "INBOX"
    );

    session.logout().unwrap();
}

#[test]
fn search_nonexistent_folder_gives_helpful_error() {
    let user = unique_user();
    send_email(&user, "Bad folder test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("DoesNotExist");
    let result = search::search(&mut session, &mut criteria);
    assert!(result.is_err());
    let err_msg = format!("{}", result.err().unwrap());
    assert!(
        err_msg.contains("does not exist"),
        "Expected 'does not exist' message, got: {err_msg}"
    );

    session.logout().unwrap();
}

// --- Mark tests ---

#[test]
fn mark_as_read() {
    let user = unique_user();
    send_email(&user, "Mark read test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1);

    let uid = results[0].uid;
    let uid_set = uid.to_string();

    session
        .test_select_and_store_flags("INBOX", &uid_set, "+FLAGS (\\Seen)")
        .unwrap();

    // Verify flag was set
    let flags = session
        .test_select_and_fetch_flags("INBOX", &uid_set)
        .unwrap();
    assert!(
        has_flag(&flags, "\\Seen"),
        "Message should be marked as Seen, got: {flags:?}"
    );

    session.logout().unwrap();
}

#[test]
fn cli_sets_and_clears_flagged_state_with_filters() {
    let user = unique_user();
    send_email_from(
        "billing@localhost",
        &user,
        "Invoice CLI flag test",
        "target",
    );
    send_email_from(
        "updates@localhost",
        &user,
        "Weekly CLI flag control",
        "control",
    );
    wait_for_delivery(&user, 2);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let accounts = [("personal", user.as_str())];
    write_multi_account_config(&config, &accounts);

    let mut set_command = slashmail_cmd(&config, &accounts);
    set_command.args([
        "--account",
        "personal",
        "mark",
        "--all-folders",
        "--from",
        "billing@localhost",
        "--subject",
        "invoice",
        "--since",
        "3m",
        "--unseen",
        "--set-flagged",
        "--yes",
    ]);
    let stdout = assert_cmd_success(set_command.output().unwrap());
    assert!(stdout.contains("Updated 1 message(s)."));

    let mut session = imap_connect(&user);
    let target_uids = session
        .test_select_and_search("INBOX", "SUBJECT \"Invoice CLI flag test\"")
        .unwrap();
    let control_uids = session
        .test_select_and_search("INBOX", "SUBJECT \"Weekly CLI flag control\"")
        .unwrap();
    assert_eq!(target_uids.len(), 1);
    assert_eq!(control_uids.len(), 1);
    let target_uid = *target_uids.iter().next().unwrap();
    let control_uid = *control_uids.iter().next().unwrap();
    let target_uid_set = target_uid.to_string();
    let control_uid_set = control_uid.to_string();
    let target_flags = session
        .test_select_and_fetch_flags("INBOX", &target_uid_set)
        .unwrap();
    assert!(
        has_flag(&target_flags, "\\Flagged"),
        "target should be flagged, got: {target_flags:?}"
    );
    let control_flags = session
        .test_select_and_fetch_flags("INBOX", &control_uid_set)
        .unwrap();
    assert!(
        !has_flag(&control_flags, "\\Flagged"),
        "control should remain unflagged, got: {control_flags:?}"
    );
    session.logout().unwrap();

    let mut clear_command = slashmail_cmd(&config, &accounts);
    clear_command.args([
        "--account",
        "personal",
        "mark",
        "--subject",
        "Invoice CLI flag test",
        "--flagged",
        "--clear-flagged",
        "--yes",
    ]);
    let stdout = assert_cmd_success(clear_command.output().unwrap());
    assert!(stdout.contains("Updated 1 message(s)."));

    let mut session = imap_connect(&user);
    let flags = session
        .test_select_and_fetch_flags("INBOX", &target_uid_set)
        .unwrap();
    assert!(
        !has_flag(&flags, "\\Flagged"),
        "target should be unflagged, got: {flags:?}"
    );
    session.logout().unwrap();
}

#[test]
fn mark_as_flagged() {
    let user = unique_user();
    send_email(&user, "Flag test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1);

    let uid = results[0].uid;
    let uid_set = uid.to_string();

    session
        .test_select_and_store_flags("INBOX", &uid_set, "+FLAGS (\\Flagged)")
        .unwrap();

    let flags = session
        .test_select_and_fetch_flags("INBOX", &uid_set)
        .unwrap();
    assert!(
        has_flag(&flags, "\\Flagged"),
        "Message should be flagged, got: {flags:?}"
    );

    session.logout().unwrap();
}

#[test]
fn mark_unread_removes_seen() {
    let user = unique_user();
    send_email(&user, "Unread test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    let uid_set = results[0].uid.to_string();

    // First mark as read
    session
        .test_select_and_store_flags("INBOX", &uid_set, "+FLAGS (\\Seen)")
        .unwrap();

    // Then mark as unread
    session
        .test_select_and_store_flags("INBOX", &uid_set, "-FLAGS (\\Seen)")
        .unwrap();

    let flags = session
        .test_select_and_fetch_flags("INBOX", &uid_set)
        .unwrap();
    assert!(
        !has_flag(&flags, "\\Seen"),
        "Message should not have Seen flag, got: {flags:?}"
    );

    session.logout().unwrap();
}

// --- All-folders search tests ---

#[test]
fn search_all_folders_with_subject_filter() {
    let user = unique_user();
    send_email(&user, "Report Q1", "body");
    send_email(&user, "Invoice 42", "body");
    send_email(&user, "Report Q2", "body");
    wait_for_delivery(&user, 3);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    // Move "Report Q2" to Archive
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    let q2_msg = results
        .iter()
        .find(|m| m.subject.contains("Report Q2"))
        .unwrap();
    let uid_set = q2_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Archive")
        .unwrap();

    // Search all folders with subject filter — should find Report Q1 (INBOX) + Report Q2 (Archive)
    let mut all_criteria = default_criteria("INBOX");
    all_criteria.all_folders = true;
    all_criteria.subject = Some("Report".to_string());
    let results = search::search(&mut session, &mut all_criteria).unwrap();

    assert_eq!(
        results.len(),
        2,
        "Should find both Report messages across folders"
    );
    assert!(results.iter().all(|m| m.subject.contains("Report")));

    let folders: Vec<_> = results.iter().filter_map(|m| m.folder.as_deref()).collect();
    assert!(folders.contains(&"INBOX"), "Should include INBOX");
    assert!(folders.contains(&"Archive"), "Should include Archive");

    session.logout().unwrap();
}

#[test]
fn delete_all_folders() {
    let user = unique_user();
    send_email(&user, "Inbox delete all", "body");
    send_email(&user, "Archive delete all", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();
    session.test_create_mailbox("Trash").unwrap();

    // Move one message to Archive
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    let archive_msg = results
        .iter()
        .find(|m| m.subject.contains("Archive delete"))
        .unwrap();
    let uid_set = archive_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Archive")
        .unwrap();

    // Delete with all_folders — should move messages from both INBOX and Archive to Trash
    let mut all_criteria = default_criteria("INBOX");
    all_criteria.all_folders = true;
    delete::delete(&mut session, &mut all_criteria, "Trash", true, false).unwrap();

    // Both INBOX and Archive should be empty
    let inbox = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(inbox.len(), 0, "INBOX should be empty");
    let archive = search::search(&mut session, &mut default_criteria("Archive")).unwrap();
    assert_eq!(archive.len(), 0, "Archive should be empty");

    // Trash should have both messages
    let trash = search::search(&mut session, &mut default_criteria("Trash")).unwrap();
    assert_eq!(trash.len(), 2, "Trash should have 2 messages");

    session.logout().unwrap();
}

#[test]
fn mark_combined_flags() {
    let user = unique_user();
    send_email(&user, "Combo flag test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1);

    let uid_set = results[0].uid.to_string();
    // Set both Seen and Flagged in a single STORE command
    session
        .test_select_and_store_flags("INBOX", &uid_set, "+FLAGS (\\Seen \\Flagged)")
        .unwrap();

    let flags = session
        .test_select_and_fetch_flags("INBOX", &uid_set)
        .unwrap();
    assert!(
        has_flag(&flags, "\\Seen"),
        "Message should have Seen flag, got: {flags:?}"
    );
    assert!(
        has_flag(&flags, "\\Flagged"),
        "Message should have Flagged flag, got: {flags:?}"
    );

    session.logout().unwrap();
}

#[test]
fn search_all_folders() {
    let user = unique_user();
    send_email(&user, "Inbox msg", "body");
    send_email(&user, "To archive", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    // Move one message to Archive
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 2);

    // Move the "To archive" message
    let archive_msg = results
        .iter()
        .find(|m| m.subject.contains("To archive"))
        .unwrap();
    let uid_set = archive_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Archive")
        .unwrap();

    // Search all folders
    let mut all_criteria = default_criteria("INBOX");
    all_criteria.all_folders = true;
    let all_results = search::search(&mut session, &mut all_criteria).unwrap();

    assert_eq!(all_results.len(), 2, "Should find messages across folders");

    let folders: Vec<_> = all_results
        .iter()
        .filter_map(|m| m.folder.as_deref())
        .collect();
    assert!(
        folders.contains(&"INBOX"),
        "Should include INBOX, got: {folders:?}"
    );
    assert!(
        folders.contains(&"Archive"),
        "Should include Archive, got: {folders:?}"
    );

    session.logout().unwrap();
}

#[test]
fn search_all_folders_skips_trash() {
    let user = unique_user();
    send_email(&user, "Keep me", "body");
    send_email(&user, "Trash me", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Trash").unwrap();

    // Move one message to Trash
    let mut criteria = default_criteria("INBOX");
    let results = search::search(&mut session, &mut criteria).unwrap();
    let trash_msg = results
        .iter()
        .find(|m| m.subject.contains("Trash me"))
        .unwrap();
    let uid_set = trash_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Trash")
        .unwrap();

    // Search all folders — Trash should be excluded
    let mut all_criteria = default_criteria("INBOX");
    all_criteria.all_folders = true;
    let all_results = search::search(&mut session, &mut all_criteria).unwrap();

    assert_eq!(
        all_results.len(),
        1,
        "Should only find INBOX message, Trash should be skipped"
    );
    assert!(all_results[0].subject.contains("Keep me"));

    session.logout().unwrap();
}

#[test]
fn search_by_body() {
    let user = unique_user();
    send_email(
        &user,
        "Body test A",
        "The quick brown fox jumps over the lazy dog",
    );
    send_email(&user, "Body test B", "Nothing interesting here");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.body = Some("quick brown fox".into());

    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].subject.contains("Body test A"));

    session.logout().unwrap();
}

#[test]
fn search_by_text() {
    let user = unique_user();
    send_email(&user, "Text test msg", "Unique payload xylophone");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);

    // TEXT searches headers + body, so searching the body content should match
    let mut criteria = default_criteria("INBOX");
    criteria.text = Some("xylophone".into());

    let results = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].subject.contains("Text test msg"));

    // TEXT also searches headers, so searching the subject should match too
    let mut criteria2 = default_criteria("INBOX");
    criteria2.text = Some("Text test msg".into());

    let results2 = search::search(&mut session, &mut criteria2).unwrap();
    assert_eq!(results2.len(), 1);

    session.logout().unwrap();
}

#[test]
fn export_skip_and_force_existing() {
    let user = unique_user();
    send_email(&user, "Export existing test", "body");
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let messages = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(messages.len(), 1);

    let tmp = tempfile::tempdir().unwrap();

    let (exported, skipped) =
        export::export_messages(&mut session, &messages, "INBOX", tmp.path(), false).unwrap();
    assert_eq!(exported, 1, "initial export");
    assert_eq!(skipped, 0, "initial export");

    let (exported, skipped) =
        export::export_messages(&mut session, &messages, "INBOX", tmp.path(), false).unwrap();
    assert_eq!(exported, 0, "non-forced re-export");
    assert_eq!(skipped, 1, "non-forced re-export");

    let (exported, skipped) =
        export::export_messages(&mut session, &messages, "INBOX", tmp.path(), true).unwrap();
    assert_eq!(exported, 1, "forced re-export");
    assert_eq!(skipped, 0, "forced re-export");

    session.logout().unwrap();
}

#[test]
fn read_displays_message_content() {
    let user = unique_user();
    send_email(
        &user,
        "Read test subject",
        "This is the body text for reading",
    );
    wait_for_delivery(&user, 1);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    let messages = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(messages.len(), 1);

    // read_messages prints to stdout — just verify it doesn't error
    let result = read::read_messages(&mut session, &messages, "INBOX");
    assert!(result.is_ok(), "read_messages should succeed: {result:?}");

    session.logout().unwrap();
}

#[test]
fn read_fetches_from_explicit_non_default_folder() {
    let user = unique_user();
    send_email(&user, "Inbox read fallback", "inbox body");
    send_email(&user, "Archive read fallback", "archive body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Archive").unwrap();

    let inbox_results = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    let archive_msg = inbox_results
        .iter()
        .find(|m| m.subject.contains("Archive read fallback"))
        .unwrap();
    let uid_set = archive_msg.uid.to_string();
    session
        .test_select_and_move_uids("INBOX", &uid_set, "Archive")
        .unwrap();

    let mut criteria = default_criteria("Archive");
    criteria.subject = Some("Archive read fallback".to_string());
    let messages = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].folder.as_deref(),
        Some("Archive"),
        "single-folder search rows preserve the resolved server folder name"
    );

    let bodies = read::fetch_message_bodies(&mut session, &messages, "Archive").unwrap();
    let raw = bodies
        .get(&("Archive".to_string(), messages[0].uid))
        .expect("body should be fetched from Archive");
    let text = String::from_utf8_lossy(raw);
    assert!(text.contains("archive body"));
    assert!(!text.contains("inbox body"));

    session.logout().unwrap();
}

#[test]
fn search_by_flagged() {
    let user = unique_user();
    send_email(&user, "Flagged msg", "body");
    send_email(&user, "Normal msg", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);

    // Flag the first message
    let mut all_uids: Vec<u32> = session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .into_iter()
        .collect();
    all_uids.sort();
    session
        .test_select_and_store_flags(
            "INBOX",
            &all_uids[0].to_string(),
            "+FLAGS.SILENT (\\Flagged)",
        )
        .unwrap();

    let mut criteria = default_criteria("INBOX");
    criteria.flagged = true;
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1, "Only the flagged message should match");

    // Unflagged should find the other one
    let mut criteria2 = default_criteria("INBOX");
    criteria2.unflagged = true;
    let results2 = search::search(&mut session, &mut criteria2).unwrap();

    assert_eq!(results2.len(), 1, "Only the unflagged message should match");

    session.logout().unwrap();
}

#[test]
fn search_by_answered() {
    let user = unique_user();
    send_email(&user, "Answered msg", "body");
    send_email(&user, "Unanswered msg", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);

    let mut all_uids: Vec<u32> = session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .into_iter()
        .collect();
    all_uids.sort();
    session
        .test_select_and_store_flags(
            "INBOX",
            &all_uids[0].to_string(),
            "+FLAGS.SILENT (\\Answered)",
        )
        .unwrap();

    let mut criteria = default_criteria("INBOX");
    criteria.answered = true;
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1, "Only the answered message should match");

    session.logout().unwrap();
}

#[test]
fn search_by_unanswered() {
    let user = unique_user();
    send_email(&user, "Answered msg", "body");
    send_email(&user, "Unanswered msg", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);

    let mut all_uids: Vec<u32> = session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .into_iter()
        .collect();
    all_uids.sort();
    session
        .test_select_and_store_flags(
            "INBOX",
            &all_uids[0].to_string(),
            "+FLAGS.SILENT (\\Answered)",
        )
        .unwrap();

    let mut criteria = default_criteria("INBOX");
    criteria.unanswered = true;
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1, "Only the unanswered message should match");
    assert_eq!(results[0].uid, all_uids[1]);

    session.logout().unwrap();
}

#[test]
fn search_by_message_id_and_thread_across_folders() {
    let user = unique_user();
    let to_addr: lettre::message::Mailbox = user_email(&user).parse().unwrap();
    let from_addr: lettre::message::Mailbox = "sender@localhost".parse().unwrap();
    let root_id = format!("<root-{user}@localhost>");
    let reply1_id = format!("<reply1-{user}@localhost>");
    let reply2_id = format!("<reply2-{user}@localhost>");
    let other_id = format!("<other-{user}@localhost>");

    let root_msg = Message::builder()
        .from(from_addr.clone())
        .to(to_addr.clone())
        .subject("Thread root")
        .message_id(Some(root_id.clone()))
        .header(ContentType::TEXT_PLAIN)
        .body("Root body".to_string())
        .unwrap();
    let reply1_msg = Message::builder()
        .from(from_addr.clone())
        .to(to_addr.clone())
        .subject("Re: Thread root")
        .message_id(Some(reply1_id.clone()))
        .in_reply_to(root_id.clone())
        .header(ContentType::TEXT_PLAIN)
        .body("First reply".to_string())
        .unwrap();
    let reply2_msg = Message::builder()
        .from(from_addr.clone())
        .to(to_addr.clone())
        .subject("Re: Thread root")
        .message_id(Some(reply2_id.clone()))
        .in_reply_to(reply1_id.clone())
        .references(format!("{root_id} {reply1_id}"))
        .header(ContentType::TEXT_PLAIN)
        .body("Second reply".to_string())
        .unwrap();
    let other_msg = Message::builder()
        .from(from_addr)
        .to(to_addr)
        .subject("Unrelated")
        .message_id(Some(other_id.clone()))
        .header(ContentType::TEXT_PLAIN)
        .body("Unrelated body".to_string())
        .unwrap();

    let mut session = imap_connect(&user);
    session.test_create_mailbox("Sent").unwrap();
    append_raw(&mut session, "INBOX", &root_msg.formatted());
    append_raw(&mut session, "Sent", &reply1_msg.formatted());
    append_raw(&mut session, "INBOX", &reply2_msg.formatted());
    append_raw(&mut session, "INBOX", &other_msg.formatted());

    // Mark root \Answered so --unanswered filters it out.
    let mut criteria = default_criteria("INBOX");
    criteria.message_id = Some(root_id.trim_matches(['<', '>']).to_string());
    let found_bare = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(found_bare.len(), 1);
    assert_eq!(found_bare[0].message_id.as_deref(), Some(root_id.as_str()));

    session
        .test_select_and_store_flags(
            "INBOX",
            &found_bare[0].uid.to_string(),
            "+FLAGS.SILENT (\\Answered)",
        )
        .unwrap();

    // Bracketed --message-id returns the exact match.
    let mut criteria = default_criteria("INBOX");
    criteria.message_id = Some(reply2_id.clone());
    let found_bracketed = search::search(&mut session, &mut criteria).unwrap();
    assert_eq!(found_bracketed.len(), 1);
    assert_eq!(
        found_bracketed[0].message_id.as_deref(),
        Some(reply2_id.as_str())
    );

    // Single-folder --thread <root> in INBOX returns root + reply2.
    let mut criteria = default_criteria("INBOX");
    criteria.thread = Some(root_id.clone());
    let inbox_thread = search::search(&mut session, &mut criteria).unwrap();
    let mut inbox_ids: Vec<&str> = inbox_thread
        .iter()
        .filter_map(|m| m.message_id.as_deref())
        .collect();
    inbox_ids.sort_unstable();
    assert_eq!(inbox_ids, vec![reply2_id.as_str(), root_id.as_str()]);

    // --all-folders --thread <root> returns all 3 messages across INBOX and Sent.
    let mut criteria = default_criteria("INBOX");
    criteria.all_folders = true;
    criteria.thread = Some(root_id.trim_matches(['<', '>']).to_string());
    let full_thread = search::search(&mut session, &mut criteria).unwrap();
    let mut full_ids: Vec<&str> = full_thread
        .iter()
        .filter_map(|m| m.message_id.as_deref())
        .collect();
    full_ids.sort_unstable();
    assert_eq!(
        full_ids,
        vec![reply1_id.as_str(), reply2_id.as_str(), root_id.as_str()]
    );

    // --all-folders --thread <root> --unanswered excludes root and keeps reply1 + reply2.
    let mut criteria = default_criteria("INBOX");
    criteria.all_folders = true;
    criteria.thread = Some(root_id.clone());
    criteria.unanswered = true;
    let unanswered_thread = search::search(&mut session, &mut criteria).unwrap();
    let mut unanswered_ids: Vec<&str> = unanswered_thread
        .iter()
        .filter_map(|m| m.message_id.as_deref())
        .collect();
    unanswered_ids.sort_unstable();
    assert_eq!(unanswered_ids, vec![reply1_id.as_str(), reply2_id.as_str()]);

    session.logout().unwrap();
}

#[test]
fn search_by_draft() {
    let user = unique_user();
    send_email(&user, "Draft msg", "body");
    send_email(&user, "Normal msg", "body");
    wait_for_delivery(&user, 2);

    let mut session = imap_connect(&user);

    let mut all_uids: Vec<u32> = session
        .test_select_and_search_all("INBOX")
        .unwrap()
        .into_iter()
        .collect();
    all_uids.sort();
    session
        .test_select_and_store_flags("INBOX", &all_uids[0].to_string(), "+FLAGS.SILENT (\\Draft)")
        .unwrap();

    let mut criteria = default_criteria("INBOX");
    criteria.draft = true;
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(results.len(), 1, "Only the draft message should match");

    session.logout().unwrap();
}

#[test]
fn search_size_range() {
    let user = unique_user();
    let tiny_body = "small";
    let medium_body = "m".repeat(5_000);
    let large_body = "x".repeat(50_000);
    send_email(&user, "Tiny msg", tiny_body);
    send_email(&user, "Medium msg", &medium_body);
    send_email(&user, "Large msg", &large_body);
    wait_for_delivery(&user, 3);

    let mut session = imap_connect(&user);
    let mut criteria = default_criteria("INBOX");
    criteria.larger = Some("1K".to_string());
    criteria.smaller = Some("10K".to_string());
    let results = search::search(&mut session, &mut criteria).unwrap();

    assert_eq!(
        results.len(),
        1,
        "Only the medium message should match the size range"
    );
    assert!(results[0].subject.contains("Medium msg"));

    session.logout().unwrap();
}

#[test]
fn cli_lists_and_saves_received_attachments() {
    let owner = unique_user();
    let binary = [0x00, 0xff, 0x11, 0x80, 0x0d, 0x0a];
    send_email_with_attachments(
        &owner,
        "Received attachments",
        "body",
        &[("résumé.bin", &binary), ("résumé.bin", &[])],
    );
    wait_for_delivery(&owner, 1);

    let mut session = imap_connect(&owner);
    let (uid, source_raw, source_flags) = only_message_in(&mut session, "INBOX");
    assert!(!source_flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Seen")));
    session.logout().unwrap();

    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    write_multi_account_config(&config_path, &[("personal", &owner)]);

    let output = slashmail_cmd(&config_path, &[("personal", &owner)])
        .args([
            "--account",
            "personal",
            "attachments",
            "--folder",
            "INBOX",
            "--json",
            &uid.to_string(),
        ])
        .output()
        .unwrap();
    let stdout = assert_cmd_success(output);
    let rows: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["part"], "2");
    assert_eq!(rows[0]["filename"], "résumé.bin");
    assert_eq!(rows[0]["content_type"], "application/octet-stream");
    assert_eq!(rows[0]["size"], binary.len());
    assert_eq!(rows[1]["part"], "3");
    assert_eq!(rows[1]["filename"], "résumé.bin");
    assert_eq!(rows[1]["content_type"], "application/octet-stream");
    assert_eq!(rows[1]["size"], 0);

    let selected_dir = tempfile::tempdir().unwrap();
    let output = slashmail_cmd(&config_path, &[("personal", &owner)])
        .args([
            "--account",
            "personal",
            "attachments",
            "--folder",
            "INBOX",
            "--save",
            "--part",
            "3",
        ])
        .arg("--output-dir")
        .arg(selected_dir.path())
        .arg(uid.to_string())
        .output()
        .unwrap();
    assert_cmd_success(output);
    assert_eq!(
        std::fs::read(selected_dir.path().join("résumé.bin")).unwrap(),
        Vec::<u8>::new()
    );

    let save_all = |output_dir: &Path| {
        let mut command = slashmail_cmd(&config_path, &[("personal", &owner)]);
        command.args([
            "--account",
            "personal",
            "attachments",
            "--folder",
            "INBOX",
            "--save",
        ]);
        command
            .arg("--output-dir")
            .arg(output_dir)
            .arg(uid.to_string());
        command
    };

    let all_dir = tempfile::tempdir().unwrap();
    assert_cmd_success(save_all(all_dir.path()).output().unwrap());
    assert_eq!(
        std::fs::read(all_dir.path().join("résumé.bin")).unwrap(),
        binary
    );
    assert_eq!(
        std::fs::read(all_dir.path().join("résumé (2).bin")).unwrap(),
        Vec::<u8>::new()
    );

    let collision_dir = tempfile::tempdir().unwrap();
    let collision_target = collision_dir.path().join("résumé (2).bin");
    let collision_sentinel = b"preserve later collision";
    std::fs::write(&collision_target, collision_sentinel).unwrap();
    let collision = save_all(collision_dir.path()).output().unwrap();
    assert!(!collision.status.success());
    assert!(String::from_utf8_lossy(&collision.stderr).contains("already exists"));
    assert!(!collision_dir.path().join("résumé.bin").exists());
    assert_eq!(
        std::fs::read(&collision_target).unwrap(),
        collision_sentinel
    );

    let first_target = all_dir.path().join("résumé.bin");
    let second_target = all_dir.path().join("résumé (2).bin");
    std::fs::write(&first_target, b"replace first").unwrap();
    std::fs::write(&second_target, b"replace second").unwrap();
    let mut force = save_all(all_dir.path());
    force.arg("--force");
    assert_cmd_success(force.output().unwrap());
    assert_eq!(std::fs::read(&first_target).unwrap(), binary);
    assert_eq!(std::fs::read(&second_target).unwrap(), Vec::<u8>::new());

    let mut session = imap_connect(&owner);
    let (uid_after, raw_after, flags_after) = only_message_in(&mut session, "INBOX");
    assert_eq!(uid_after, uid);
    assert_eq!(raw_after, source_raw);
    assert_eq!(flags_after, source_flags);
    assert!(!flags_after
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Seen")));
    session.logout().unwrap();
}

#[test]
fn cli_sanitizes_received_attachment_paths_without_mutating_source() {
    let owner = unique_user();
    let bytes = b"path traversal payload";
    send_email_with_attachments(
        &owner,
        "Unsafe received attachment",
        "body",
        &[("../escape.bin", bytes)],
    );
    wait_for_delivery(&owner, 1);

    let mut session = imap_connect(&owner);
    let (uid, source_raw, source_flags) = only_message_in(&mut session, "INBOX");
    assert!(!source_flags
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Seen")));
    session.logout().unwrap();

    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    write_multi_account_config(&config_path, &[("personal", &owner)]);
    let parent = tempfile::tempdir().unwrap();
    let output_dir = parent.path().join("attachments");

    let listing = slashmail_cmd(&config_path, &[("personal", &owner)])
        .args([
            "--account",
            "personal",
            "attachments",
            "--folder",
            "INBOX",
            "--json",
            &uid.to_string(),
        ])
        .output()
        .unwrap();
    let stdout = assert_cmd_success(listing);
    let rows: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(rows[0]["part"], "2");
    assert_eq!(rows[0]["filename"], "../escape.bin");
    assert_eq!(rows[0]["size"], bytes.len());

    let mut command = slashmail_cmd(&config_path, &[("personal", &owner)]);
    command.args([
        "--account",
        "personal",
        "attachments",
        "--folder",
        "INBOX",
        "--save",
        "--part",
        "2",
    ]);
    command
        .arg("--output-dir")
        .arg(&output_dir)
        .arg(uid.to_string());
    assert_cmd_success(command.output().unwrap());

    assert_eq!(std::fs::read(output_dir.join("escape.bin")).unwrap(), bytes);
    assert!(!parent.path().join("escape.bin").exists());

    let mut session = imap_connect(&owner);
    let (uid_after, raw_after, flags_after) = only_message_in(&mut session, "INBOX");
    assert_eq!(uid_after, uid);
    assert_eq!(raw_after, source_raw);
    assert_eq!(flags_after, source_flags);
    assert!(!flags_after
        .iter()
        .any(|flag| flag.eq_ignore_ascii_case("\\Seen")));
    session.logout().unwrap();
}

fn uid_with_subject(session: &mut ImapSession, subject: &str) -> u32 {
    let mut criteria = default_criteria("INBOX");
    criteria.subject = Some(subject.to_string());
    let messages = search::search(session, &mut criteria).unwrap();
    assert_eq!(messages.len(), 1, "expected one message titled {subject}");
    messages[0].uid
}

fn personal_cmd(owner: &str, dir: &Path) -> Command {
    let config = dir.join("config.toml");
    let accounts = [("personal", owner)];
    write_multi_account_config(&config, &accounts);
    let mut command = slashmail_cmd(&config, &accounts);
    command.args(["--account", "personal"]);
    command
}

#[test]
fn cli_search_json_reports_thread_ids_and_flags() {
    let owner = unique_user();
    let root_id = format!("<root-{owner}@example.com>");
    let follow_id = format!("<follow-{owner}@example.com>");
    let origin_id = format!("<origin-{owner}@example.com>");
    let message = |subject: &str, id: &str| {
        Message::builder()
            .from("alice@localhost".parse().unwrap())
            .to(user_email(&owner).parse().unwrap())
            .subject(subject)
            .message_id(Some(id.to_string()))
            .header(ContentType::TEXT_PLAIN)
    };
    send_test_message(
        &message("Root topic", &root_id)
            .body("root".to_string())
            .unwrap(),
    );
    send_test_message(
        &message("Follow-up note", &follow_id)
            .in_reply_to(root_id.clone())
            .references(format!("{origin_id} {root_id}"))
            .body("follow".to_string())
            .unwrap(),
    );
    wait_for_delivery(&owner, 2);

    let mut session = imap_connect(&owner);
    let root_uid = uid_with_subject(&mut session, "Root topic");
    let follow_uid = uid_with_subject(&mut session, "Follow-up note");
    session
        .test_select_and_store_flags("INBOX", &root_uid.to_string(), "+FLAGS (\\Seen \\Answered)")
        .unwrap();
    session
        .test_select_and_store_flags("INBOX", &follow_uid.to_string(), "+FLAGS (\\Flagged)")
        .unwrap();
    session.logout().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut command = personal_cmd(&owner, tmp.path());
    command.args(["search", "--json"]);
    let rows: serde_json::Value =
        serde_json::from_str(&assert_cmd_success(command.output().unwrap())).unwrap();
    let row = |uid: u32| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["uid"] == uid)
            .unwrap()
            .clone()
    };

    let root = row(root_uid);
    assert_eq!(root["message_id"], root_id.as_str());
    assert_eq!(root["in_reply_to"], serde_json::json!([]));
    assert_eq!(root["references"], serde_json::json!([]));
    assert_eq!(
        (&root["seen"], &root["answered"], &root["flagged"]),
        (&true.into(), &true.into(), &false.into())
    );

    let follow = row(follow_uid);
    assert_eq!(follow["message_id"], follow_id.as_str());
    assert_eq!(follow["in_reply_to"], serde_json::json!([root_id]));
    assert_eq!(
        follow["references"],
        serde_json::json!([origin_id, root_id])
    );
    assert_eq!(
        (&follow["seen"], &follow["answered"], &follow["flagged"]),
        (&false.into(), &false.into(), &true.into())
    );
}

#[test]
fn cli_read_uid_json_returns_exact_message_without_marking_seen() {
    let owner = unique_user();
    send_email_with_attachments(
        &owner,
        "Same subject",
        "evidence body",
        &[("screenshot.png", b"\x89PNG-bytes")],
    );
    send_email(&owner, "Same subject", "other body");
    wait_for_delivery(&owner, 2);

    let mut session = imap_connect(&owner);
    let messages = search::search(&mut session, &mut default_criteria("INBOX")).unwrap();
    assert_eq!(messages.len(), 2);
    let uid = messages.iter().map(|message| message.uid).min().unwrap();
    let other_uid = messages.iter().map(|message| message.uid).max().unwrap();
    let missing_uid = other_uid + 100;
    session.logout().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut command = personal_cmd(&owner, tmp.path());
    command.args([
        "read",
        "--folder",
        "INBOX",
        "--json",
        "--uid",
        &uid.to_string(),
    ]);
    let json: serde_json::Value =
        serde_json::from_str(&assert_cmd_success(command.output().unwrap())).unwrap();
    let read = json.as_array().unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0]["uid"], uid);
    assert_eq!(read[0]["folder"], "INBOX");
    assert_eq!(read[0]["seen"], false);
    assert!(read[0]["body"].as_str().unwrap().contains("evidence body"));
    assert_eq!(read[0]["attachments"][0]["filename"], "screenshot.png");
    assert_eq!(read[0]["attachments"][0]["size"], 10);

    let mut command = personal_cmd(&owner, tmp.path());
    command.args(["read", "--uid", &uid.to_string()]);
    let text = assert_cmd_success(command.output().unwrap());
    assert!(text.contains("evidence body"));
    assert!(!text.contains("other body"));

    let mut command = personal_cmd(&owner, tmp.path());
    command.args(["read", "--json", "--uid", &missing_uid.to_string()]);
    let output = command.output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains(&format!("UID(s) {missing_uid} not found")));

    // Repeatable --uid preserves caller order (deduplicated) in JSON and text without marking seen.
    let mut command = personal_cmd(&owner, tmp.path());
    command.args([
        "read",
        "--json",
        "--uid",
        &other_uid.to_string(),
        "--uid",
        &uid.to_string(),
        "--uid",
        &other_uid.to_string(),
    ]);
    let json: serde_json::Value =
        serde_json::from_str(&assert_cmd_success(command.output().unwrap())).unwrap();
    let uids: Vec<u64> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["uid"].as_u64().unwrap())
        .collect();
    assert_eq!(uids, vec![u64::from(other_uid), u64::from(uid)]);

    let mut command = personal_cmd(&owner, tmp.path());
    command.args([
        "read",
        "--uid",
        &other_uid.to_string(),
        "--uid",
        &uid.to_string(),
        "--uid",
        &other_uid.to_string(),
    ]);
    let text = assert_cmd_success(command.output().unwrap());
    let first = text.find("other body").unwrap();
    let second = text.find("evidence body").unwrap();
    assert!(first < second, "{text}");

    let mut session = imap_connect(&owner);
    for check_uid in [uid, other_uid] {
        let flags = session
            .test_select_and_fetch_flags("INBOX", &check_uid.to_string())
            .unwrap();
        assert!(!has_flag(&flags, "\\Seen"));
    }
    session.logout().unwrap();
}

#[test]
fn cli_draft_and_reply_json_receipts_identify_the_saved_drafts() {
    let owner = unique_user();
    send_email(&owner, "Please advise", "question");
    wait_for_delivery(&owner, 1);
    create_drafts_folder(&owner);
    let mut session = imap_connect(&owner);
    let source_uid = uid_with_subject(&mut session, "Please advise");
    session.logout().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut command = personal_cmd(&owner, tmp.path());
    command.args([
        "draft",
        "--json",
        "--to",
        "friend@example.com",
        "--subject",
        "Fresh draft",
        "--drafts-folder",
        "Drafts",
    ]);
    let draft: serde_json::Value =
        serde_json::from_str(&assert_cmd_success(output_with_stdin(command, "hello"))).unwrap();

    let mut command = personal_cmd(&owner, tmp.path());
    command.args([
        "reply",
        "--json",
        "--drafts-folder",
        "Drafts",
        &source_uid.to_string(),
    ]);
    let reply: serde_json::Value =
        serde_json::from_str(&assert_cmd_success(output_with_stdin(command, "answer"))).unwrap();

    assert_eq!(draft["account"], "personal");
    assert_eq!(draft["folder"], "Drafts");
    assert_eq!(draft["to"], serde_json::json!(["friend@example.com"]));
    assert_eq!(draft["subject"], "Fresh draft");
    assert_eq!(reply["subject"], "Re: Please advise");
    assert_eq!(reply["to"], serde_json::json!(["sender@localhost"]));

    let mut session = imap_connect(&owner);
    for receipt in [&draft, &reply] {
        let uid = receipt["uid"].as_u64().unwrap() as u32;
        let header_bytes = session
            .test_select_and_fetch_message_id_header("Drafts", uid)
            .unwrap();
        let (headers, _) = mailparse::parse_headers(&header_bytes).unwrap();
        assert_eq!(
            headers.get_first_value("Message-ID").as_deref(),
            receipt["message_id"].as_str()
        );
    }
    session.logout().unwrap();
}

fn subjects_in(session: &mut ImapSession, folder: &str) -> Vec<String> {
    let mut subjects: Vec<String> = search::search(session, &mut default_criteria(folder))
        .unwrap()
        .into_iter()
        .map(|message| message.subject)
        .collect();
    subjects.sort();
    subjects
}

fn append_raw(session: &mut ImapSession, folder: &str, raw: &[u8]) {
    assert!(matches!(
        session.append_draft(folder, raw),
        AppendAttempt::Saved { .. }
    ));
}

#[test]
fn cli_move_selects_by_recipient_filter_and_moves_to_dest() {
    let owner = unique_user();
    let other = unique_user();
    send_email(&owner, "Addressed to owner", "body");
    send_email_with_cc(
        "sender@localhost",
        &other,
        &owner,
        "Addressed to other",
        "body",
    );
    wait_for_delivery(&owner, 2);
    let mut session = imap_connect(&owner);
    session.test_create_mailbox("Archive").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other_address = user_email(&other);
    let move_args = ["move", "--to", other_address.as_str(), "--dest", "Archive"];

    let dry_run = assert_cmd_success(
        personal_cmd(&owner, dir.path())
            .args(move_args)
            .arg("--dry-run")
            .output()
            .unwrap(),
    );
    assert!(
        dry_run.contains("1 message(s) would be moved to Archive"),
        "{dry_run}"
    );
    assert_eq!(
        subjects_in(&mut session, "INBOX"),
        ["Addressed to other", "Addressed to owner"]
    );
    assert!(subjects_in(&mut session, "Archive").is_empty());

    let moved = assert_cmd_success(
        personal_cmd(&owner, dir.path())
            .args(move_args)
            .arg("--yes")
            .output()
            .unwrap(),
    );
    assert!(moved.contains("Moved 1 message(s) to Archive"), "{moved}");
    assert_eq!(subjects_in(&mut session, "INBOX"), ["Addressed to owner"]);
    assert_eq!(subjects_in(&mut session, "Archive"), ["Addressed to other"]);
    session.logout().unwrap();
}

#[test]
fn cli_terminal_output_is_inert_while_json_and_export_keep_original_data() {
    let owner = unique_user();
    let long_name = "Mallory Example With A Deliberately Long Display Name";
    let subject_tail = "quarterly results for the whole organisation and more";
    let raw = format!(
        "From: \"{long_name}\x1b]52;c;cHduZWQ=\x07\" <evil@localhost>\r\n\
         To: {owner}@localhost\r\n\
         Subject: Inert \x1b[2J\x1b]0;pwned\x07{subject_tail}\r\n\
         Date: Mon, 1 Apr 2026 10:00:00 +0200\r\n\
         Message-ID: <inert-{owner}@example.com>\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n\
         Line one\ttabbed \u{fc}n\u{ef}code\r\n\
         \x1b]8;;http://evil.example\x1b\\click here\x1b]8;;\x1b\\\x1b[31m\r\n\
         Line three\x1bP+q\x1b\\\r\n"
    )
    .into_bytes();
    let mut session = imap_connect(&owner);
    session.test_create_mailbox("Trash").unwrap();
    append_raw(&mut session, "INBOX", &raw);
    let dir = tempfile::tempdir().unwrap();
    let is_inert = |text: &str| {
        !text
            .chars()
            .any(|c| matches!(c, '\u{1b}' | '\u{7}' | '\u{9b}' | '\u{9d}'))
    };

    let search = personal_cmd(&owner, dir.path())
        .args(["search", "--subject", "Inert"])
        .output()
        .unwrap();
    let table = assert_cmd_success(search);
    assert!(is_inert(&table), "{table:?}");
    assert!(table.contains("Inert"), "{table}");

    let json = assert_cmd_success(
        personal_cmd(&owner, dir.path())
            .args(["search", "--subject", "Inert", "--json"])
            .output()
            .unwrap(),
    );
    let rows: serde_json::Value = serde_json::from_str(&json).unwrap();
    let subject = rows[0]["subject"].as_str().unwrap();
    assert!(
        subject.ends_with(subject_tail) && subject.chars().count() > 60,
        "{subject:?}"
    );
    assert!(
        subject.contains('\u{1b}'),
        "JSON must keep the decoded original"
    );
    let from = rows[0]["from"].as_str().unwrap();
    assert!(
        from.contains(long_name) && from.chars().count() > 40,
        "{from:?}"
    );
    assert_eq!(rows[0]["date"], "Mon, 1 Apr 2026 10:00:00 +0200");

    let read = assert_cmd_success(
        personal_cmd(&owner, dir.path())
            .args(["read", "--subject", "Inert"])
            .output()
            .unwrap(),
    );
    assert!(is_inert(&read), "{read:?}");
    assert!(
        read.contains("Line one\ttabbed \u{fc}n\u{ef}code\nclick here\nLine three"),
        "{read:?}"
    );

    let dry_run = personal_cmd(&owner, dir.path())
        .args(["delete", "--subject", "Inert", "--dry-run"])
        .output()
        .unwrap();
    assert!(is_inert(&String::from_utf8_lossy(&dry_run.stderr)));
    assert!(is_inert(&assert_cmd_success(dry_run)));

    let out = dir.path().join("out");
    let export = personal_cmd(&owner, dir.path())
        .args(["export", "--subject", "Inert", "--yes", "-o"])
        .arg(&out)
        .output()
        .unwrap();
    assert_cmd_success(export);
    let exported: Vec<_> = std::fs::read_dir(&out).unwrap().collect();
    assert_eq!(exported.len(), 1);
    let path = exported[0].as_ref().unwrap().path();
    assert_eq!(std::fs::read(path).unwrap(), raw);
    session.logout().unwrap();
}

#[test]
fn cli_export_keeps_collision_prone_folders_distinct_and_private() {
    let owner = unique_user();
    let mut session = imap_connect(&owner);
    let mut expected = Vec::new();
    for folder in ["Work/Projects", "Work_Projects"] {
        // Exact spellings are unit-tested per platform in src/export.rs.
        let file = format!("{}_1.eml", export::encode_folder_name(folder));
        session.test_create_mailbox(folder).unwrap();
        let raw = format!(
            "From: a@localhost\r\nSubject: Export from {folder}\r\n\
             Date: Mon, 1 Apr 2026 10:00:00 +0000\r\n\r\nBody for {folder}\r\n"
        )
        .into_bytes();
        append_raw(&mut session, folder, &raw);
        assert_eq!(
            session
                .test_select_and_search_all(folder)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [1],
            "{folder} must reuse UID 1"
        );
        expected.push((file, raw));
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let export = |force: bool| {
        let mut command = personal_cmd(&owner, dir.path());
        command
            .args([
                "export",
                "--all-folders",
                "--subject",
                "Export from",
                "--yes",
                "-o",
            ])
            .arg(&out);
        if force {
            command.arg("--force");
        }
        assert_cmd_success(command.output().unwrap())
    };

    let first = export(false);
    assert!(first.contains("Exported 2 message(s)"), "{first}");
    for (file, raw) in &expected {
        let path = out.join(file);
        assert_eq!(&std::fs::read(&path).unwrap(), raw, "{file}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{file} mode {mode:o}");
        }
    }

    let second = export(false);
    assert!(
        second.contains("Exported 0 message(s)") && second.contains("2 skipped"),
        "{second}"
    );
    let forced = export(true);
    assert!(forced.contains("Exported 2 message(s)"), "{forced}");
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
    session.logout().unwrap();
}

#[test]
fn cli_action_commands_emit_json_receipts_for_dry_run_and_apply() {
    let owner = unique_user();
    let mut session = imap_connect(&owner);
    session.test_create_mailbox("Archive").unwrap();
    session.test_create_mailbox("Trash").unwrap();

    send_email(&owner, "Receipt Mark", "mark body");
    send_email(&owner, "Receipt Move", "move body");
    send_email(&owner, "Receipt Delete", "delete body");
    send_email_with_attachments(
        &owner,
        "Receipt Attachments",
        "att body",
        &[("note.txt", b"hello")],
    );
    wait_for_delivery(&owner, 4);

    let dir = tempfile::tempdir().unwrap();
    let run_json = |args: &[&str]| -> serde_json::Value {
        let mut command = personal_cmd(&owner, dir.path());
        command.args(args);
        let out = assert_cmd_success(command.output().unwrap());
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("invalid JSON {e}: {out}"))
    };

    // Find UID of the attachment message via search --json.
    let rows = run_json(&["search", "--subject", "Receipt Attachments", "--json"]);
    let att_uid = rows[0]["uid"].as_u64().unwrap().to_string();

    // attachments --save --dry-run --json / --save --json
    let att_dir = dir.path().join("atts");
    let att_dir_str = att_dir.to_str().unwrap();
    let att_dry = run_json(&[
        "attachments",
        &att_uid,
        "--save",
        "--dry-run",
        "--json",
        "-o",
        att_dir_str,
    ]);
    assert!(!att_dir.exists());
    assert_eq!(att_dry["action"], "save_attachments");
    assert_eq!(att_dry["account"], "personal");
    assert_eq!(att_dry["folder"], "INBOX");
    assert_eq!(att_dry["dry_run"], true);
    assert_eq!(att_dry["saved"], 0);
    assert_eq!(att_dry["files"].as_array().unwrap().len(), 1);
    assert_eq!(att_dry["files"][0]["filename"], "note.txt");
    assert_eq!(att_dry["files"][0]["size"], 5);

    let att_saved = run_json(&[
        "attachments",
        &att_uid,
        "--save",
        "--json",
        "-o",
        att_dir_str,
    ]);
    assert_eq!(att_saved["action"], "save_attachments");
    assert_eq!(att_saved["dry_run"], false);
    assert_eq!(att_saved["saved"], 1);
    assert_eq!(
        std::fs::read(att_saved["files"][0]["path"].as_str().unwrap()).unwrap(),
        b"hello"
    );

    // export --dry-run --json / --yes --json
    let exp_dir = dir.path().join("exp");
    let exp_dir_str = exp_dir.to_str().unwrap();
    let exp_dry = run_json(&[
        "export",
        "--subject",
        "Receipt Mark",
        "-o",
        exp_dir_str,
        "--dry-run",
        "--json",
    ]);
    assert!(!exp_dir.exists());
    assert_eq!(exp_dry["action"], "export");
    assert_eq!(exp_dry["account"], "personal");
    assert_eq!(exp_dry["dry_run"], true);
    assert_eq!(exp_dry["matched"], 1);
    assert_eq!(exp_dry["exported"], 0);
    assert_eq!(exp_dry["skipped"], 0);
    assert_eq!(exp_dry["vanished"], 0);
    assert_eq!(exp_dry["files"][0]["status"], "planned");

    let exp_yes = run_json(&[
        "export",
        "--subject",
        "Receipt Mark",
        "-o",
        exp_dir_str,
        "--yes",
        "--json",
    ]);
    assert_eq!(exp_yes["action"], "export");
    assert_eq!(exp_yes["dry_run"], false);
    assert_eq!(exp_yes["matched"], 1);
    assert_eq!(exp_yes["exported"], 1);
    assert_eq!(exp_yes["skipped"], 0);
    assert_eq!(exp_yes["vanished"], 0);
    assert_eq!(exp_yes["files"][0]["status"], "exported");
    assert!(Path::new(exp_yes["files"][0]["path"].as_str().unwrap()).is_file());

    // mark --dry-run --json / --yes --json
    let mark_dry = run_json(&[
        "mark",
        "--subject",
        "Receipt Mark",
        "--read",
        "--set-flagged",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(mark_dry["action"], "mark");
    assert_eq!(mark_dry["account"], "personal");
    assert_eq!(mark_dry["dry_run"], true);
    assert_eq!(mark_dry["flags"], serde_json::json!(["read", "flagged"]));
    assert_eq!(mark_dry["matched"], 1);
    assert_eq!(mark_dry["updated"], 0);
    assert_eq!(mark_dry["vanished"], 0);

    let mark_yes = run_json(&[
        "mark",
        "--subject",
        "Receipt Mark",
        "--read",
        "--set-flagged",
        "--yes",
        "--json",
    ]);
    assert_eq!(mark_yes["action"], "mark");
    assert_eq!(mark_yes["dry_run"], false);
    assert_eq!(mark_yes["matched"], 1);
    assert_eq!(mark_yes["updated"], 1);
    assert_eq!(mark_yes["vanished"], 0);
    assert_eq!(mark_yes["messages"].as_array().unwrap().len(), 1);

    // move --dry-run --json / --yes --json
    let move_dry = run_json(&[
        "move",
        "--subject",
        "Receipt Move",
        "--dest",
        "Archive",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(move_dry["action"], "move");
    assert_eq!(move_dry["account"], "personal");
    assert_eq!(move_dry["dry_run"], true);
    assert_eq!(move_dry["destination"], "Archive");
    assert_eq!(move_dry["matched"], 1);
    assert_eq!(move_dry["moved"], 0);
    assert_eq!(move_dry["vanished"], 0);

    let move_yes = run_json(&[
        "move",
        "--subject",
        "Receipt Move",
        "--dest",
        "Archive",
        "--yes",
        "--json",
    ]);
    assert_eq!(move_yes["action"], "move");
    assert_eq!(move_yes["dry_run"], false);
    assert_eq!(move_yes["destination"], "Archive");
    assert_eq!(move_yes["matched"], 1);
    assert_eq!(move_yes["moved"], 1);
    assert_eq!(move_yes["vanished"], 0);

    // delete --dry-run --json / --yes --json
    let del_dry = run_json(&[
        "delete",
        "--subject",
        "Receipt Delete",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(del_dry["action"], "delete");
    assert_eq!(del_dry["account"], "personal");
    assert_eq!(del_dry["dry_run"], true);
    assert_eq!(del_dry["destination"], "Trash");
    assert_eq!(del_dry["matched"], 1);
    assert_eq!(del_dry["moved"], 0);
    assert_eq!(del_dry["vanished"], 0);

    let del_yes = run_json(&["delete", "--subject", "Receipt Delete", "--yes", "--json"]);
    assert_eq!(del_yes["action"], "delete");
    assert_eq!(del_yes["dry_run"], false);
    assert_eq!(del_yes["destination"], "Trash");
    assert_eq!(del_yes["matched"], 1);
    assert_eq!(del_yes["moved"], 1);
    assert_eq!(del_yes["vanished"], 0);

    // Confirm GreenMail mailbox state reflects applied move & delete.
    assert_eq!(
        search::search(&mut session, &mut default_criteria("Archive"))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search::search(&mut session, &mut default_criteria("Trash"))
            .unwrap()
            .len(),
        1
    );
    session.logout().unwrap();
}

#[test]
fn cli_folder_create_and_move_create_dest_against_greenmail() {
    let owner = unique_user();
    let mut session = imap_connect(&owner);
    send_email(&owner, "File Me", "folder creation body");
    wait_for_delivery(&owner, 1);

    let dir = tempfile::tempdir().unwrap();
    let run_json = |args: &[&str]| -> serde_json::Value {
        let mut command = personal_cmd(&owner, dir.path());
        command.args(args);
        let out = assert_cmd_success(command.output().unwrap());
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("invalid JSON {e}: {out}"))
    };

    // folder create --dry-run --json does not create.
    let dry = run_json(&["folder", "create", "Projects", "--dry-run", "--json"]);
    assert_eq!(dry["action"], "create_folder");
    assert_eq!(dry["account"], "personal");
    assert_eq!(dry["folder"], "Projects");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["created"], false);
    assert!(search::lookup_mailbox(&mut session, "Projects")
        .unwrap()
        .is_none());

    // folder create creates the folder and rejects duplicate without --if-not-exists.
    let created = run_json(&["folder", "create", "Projects", "--json"]);
    assert_eq!(created["created"], true);
    assert_eq!(created["dry_run"], false);
    assert!(search::lookup_mailbox(&mut session, "Projects")
        .unwrap()
        .is_some());

    let mut dup_cmd = personal_cmd(&owner, dir.path());
    dup_cmd.args(["folder", "create", "Projects", "--json"]);
    let dup_out = dup_cmd.output().unwrap();
    assert_eq!(dup_out.status.code(), Some(1));
    assert!(dup_out.stdout.is_empty());

    // --if-not-exists succeeds with created: false.
    let existing = run_json(&["folder", "create", "Projects", "--if-not-exists", "--json"]);
    assert_eq!(existing["created"], false);
    assert_eq!(existing["folder"], "Projects");

    // Nested and non-ASCII folder creation.
    let nested = run_json(&["folder", "create", "Projects/2026", "--json"]);
    assert_eq!(nested["created"], true);
    assert_eq!(nested["folder"], "Projects/2026");

    let cafe = run_json(&["folder", "create", "Café", "--json"]);
    assert_eq!(cafe["created"], true);
    assert_eq!(cafe["folder"], slashmail::utf7::encode("Café"));
    assert!(search::lookup_mailbox(&mut session, "Café")
        .unwrap()
        .is_some());

    // move --create-dest skips CREATE on --dry-run and on 0 matches.
    let move_dry = run_json(&[
        "move",
        "--dest",
        "Filed",
        "--create-dest",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(move_dry["dry_run"], true);
    assert!(!move_dry
        .as_object()
        .unwrap()
        .contains_key("created_destination"));
    assert!(search::lookup_mailbox(&mut session, "Filed")
        .unwrap()
        .is_none());

    let move_zero = run_json(&[
        "move",
        "--dest",
        "Filed",
        "--create-dest",
        "--subject",
        "nomatch",
        "--yes",
        "--json",
    ]);
    assert_eq!(move_zero["matched"], 0);
    assert_eq!(move_zero["moved"], 0);
    assert!(!move_zero
        .as_object()
        .unwrap()
        .contains_key("created_destination"));
    assert!(search::lookup_mailbox(&mut session, "Filed")
        .unwrap()
        .is_none());

    // move --create-dest creates the destination and moves the message.
    let move_yes = run_json(&[
        "move",
        "--dest",
        "Filed",
        "--create-dest",
        "--subject",
        "File Me",
        "--yes",
        "--json",
    ]);
    assert_eq!(move_yes["action"], "move");
    assert_eq!(move_yes["destination"], "Filed");
    assert_eq!(move_yes["created_destination"], true);
    assert_eq!(move_yes["matched"], 1);
    assert_eq!(move_yes["moved"], 1);
    assert_eq!(move_yes["vanished"], 0);
    assert_eq!(
        search::search(&mut session, &mut default_criteria("Filed"))
            .unwrap()
            .len(),
        1
    );
    session.logout().unwrap();
}
