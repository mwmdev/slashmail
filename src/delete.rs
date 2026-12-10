use anyhow::{bail, Context, Result};

use crate::connection::ImapSession;
use crate::display::{display_messages_with_folder, sanitize_folder_name, spinner};
use crate::search::{self, SearchCriteria};

pub fn search_and_move(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    dest: &str,
    yes: bool,
    dry_run: bool,
) -> Result<()> {
    search_and_move_with_account(session, criteria, dest, yes, dry_run, None)
}

pub fn search_and_move_with_account(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    dest: &str,
    yes: bool,
    dry_run: bool,
    account_name: Option<&str>,
) -> Result<()> {
    session.ensure_safe_move_supported()?;
    let dest_mailbox =
        search::lookup_mailbox(session, dest)?.ok_or_else(|| search::missing_folder(dest))?;
    let safe_dest = sanitize_folder_name(&dest_mailbox.name);
    if !dest_mailbox.is_selectable() {
        bail!("Destination folder '{safe_dest}' is not selectable");
    }
    let dest = dest_mailbox.name;

    let sp = spinner("Searching...");
    let mut messages = search::search_excluding(session, criteria, Some(&dest))?;
    sp.finish();
    search::ensure_all_uids_present(&criteria.uids, &messages, &criteria.folder)?;
    if let Some(account) = account_name {
        for msg in &mut messages {
            msg.account = Some(account.to_string());
        }
    }

    if messages.is_empty() {
        println!("No messages match the criteria.");
        return Ok(());
    }

    display_messages_with_folder(&messages, criteria.all_folders);

    if dry_run {
        println!(
            "Dry run: {} message(s) would be moved to {safe_dest}.",
            messages.len()
        );
        return Ok(());
    }

    // Validate every row's mailbox identity before any mutation.
    let groups = search::group_message_uids(&messages, &criteria.folder)?;

    if !yes {
        let confirm = inquire::Confirm::new(&format!(
            "Move {} message(s) to {safe_dest}?",
            messages.len()
        ))
        .with_default(false)
        .prompt()
        .context("Prompt failed (use --yes to skip confirmation or --dry-run to preview)")?;

        if !confirm {
            println!("Aborted.");
            return Ok(());
        }
    }

    let sp = spinner(&format!("Moving to {safe_dest}..."));

    let mut total = 0usize;
    for (folder, (uid_validity, uids)) in &groups {
        let failed = |total: usize| {
            format!(
                "Failed to move messages from '{}' to '{safe_dest}' ({total} already moved)",
                sanitize_folder_name(folder)
            )
        };
        search::select_verified(session, folder, *uid_validity).with_context(|| failed(total))?;
        for chunk in &search::build_uid_set(uids) {
            let present = search::existing_uids(session, chunk).with_context(|| failed(total))?;
            for set in &search::build_uid_set(&present) {
                session
                    .uid_move_or_fallback(set, &dest)
                    .with_context(|| failed(total))?;
                total += search::uid_set_len(set);
            }
        }
    }
    sp.finish();

    println!("Moved {total} message(s) to {safe_dest}.");
    report_vanished(messages.len(), total);
    Ok(())
}

/// Report searched messages that another client removed before the action,
/// so receipts count only messages the server still had.
pub fn report_vanished(searched: usize, acted: usize) {
    let vanished = searched.saturating_sub(acted);
    if vanished > 0 {
        println!("{vanished} message(s) no longer existed and were skipped.");
    }
}

pub fn delete(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    trash_folder: &str,
    yes: bool,
    dry_run: bool,
) -> Result<()> {
    delete_with_account(session, criteria, trash_folder, yes, dry_run, None)
}

pub fn delete_with_account(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    trash_folder: &str,
    yes: bool,
    dry_run: bool,
    account_name: Option<&str>,
) -> Result<()> {
    search_and_move_with_account(session, criteria, trash_folder, yes, dry_run, account_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn scripted_delete_session<F>(caps: &str, handler: F) -> (ImapSession, thread::JoinHandle<()>)
    where
        F: FnOnce(&mut BufReader<std::net::TcpStream>, &mut std::net::TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let caps = caps.to_string();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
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

    fn criteria() -> SearchCriteria {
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
            draft: false,
            limit: None,
            client_order: false,
        }
    }

    #[test]
    fn dry_run_validates_move_capability_and_selectable_destination() {
        let (mut session, server) = scripted_delete_session("IMAP4rev1", |_, _| {});
        let err = search_and_move(&mut session, &mut criteria(), "Trash", false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("MOVE or UIDPLUS"), "{err}");
        drop(session);
        server.join().unwrap();

        let (mut session, server) = scripted_delete_session("IMAP4rev1 MOVE", |reader, stream| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap();
            write!(
                stream,
                "* LIST () \"/\" INBOX\r\n* LIST (\\Noselect) \"/\" Container\r\n{tag} OK list\r\n"
            )
            .unwrap();
        });
        let err = search_and_move(&mut session, &mut criteria(), "Container", false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not selectable"), "{err}");
        drop(session);
        server.join().unwrap();

        let (mut session, server) = scripted_delete_session("IMAP4rev1 MOVE", |reader, stream| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap();
            write!(stream, "* LIST () \"/\" INBOX\r\n{tag} OK list\r\n").unwrap();
        });
        let err = search_and_move(&mut session, &mut criteria(), "Missing", false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
        drop(session);
        server.join().unwrap();
    }
}
