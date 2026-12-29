use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::connection::ImapSession;
pub use crate::display::report_vanished;
use crate::display::{display_messages_with_folder, sanitize_folder_name, spinner, MessageRow};
use crate::search::{self, SearchCriteria};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ActionMessage {
    pub folder: String,
    pub uid: u32,
}

/// Deduplicate `messages` in order using each row's raw server folder name.
pub fn action_messages(messages: &[MessageRow], default_folder: &str) -> Vec<ActionMessage> {
    let mut seen = HashSet::with_capacity(messages.len());
    let mut planned = Vec::with_capacity(messages.len());
    for msg in messages {
        let folder = msg
            .listed_folder
            .as_ref()
            .map(|f| f.as_str())
            .or(msg.folder.as_deref())
            .unwrap_or(default_folder)
            .to_string();
        if seen.insert((folder.clone(), msg.uid)) {
            planned.push(ActionMessage {
                folder,
                uid: msg.uid,
            });
        }
    }
    planned
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MoveReceipt {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub dry_run: bool,
    pub destination: String,
    pub matched: usize,
    pub moved: usize,
    pub vanished: usize,
    pub messages: Vec<ActionMessage>,
}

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
    search_and_move_with_receipt(
        session,
        criteria,
        dest,
        "move",
        yes,
        dry_run,
        false,
        account_name,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn search_and_move_with_receipt(
    session: &mut ImapSession,
    criteria: &mut SearchCriteria,
    dest: &str,
    action: &str,
    yes: bool,
    dry_run: bool,
    json: bool,
    account_name: Option<&str>,
) -> Result<Option<MoveReceipt>> {
    if json && !yes && !dry_run {
        bail!("--json requires --yes or --dry-run");
    }

    session.ensure_safe_move_supported()?;
    let dest_mailbox =
        search::lookup_mailbox(session, dest)?.ok_or_else(|| search::missing_folder(dest))?;
    let safe_dest = sanitize_folder_name(&dest_mailbox.name);
    if !dest_mailbox.is_selectable() {
        bail!("Destination folder '{safe_dest}' is not selectable");
    }
    let dest = dest_mailbox.to_listed_mailbox()?;

    let sp = spinner("Searching...");
    let mut messages = search::search_excluding(session, criteria, Some(&dest))?;
    sp.finish();
    search::ensure_all_uids_present(&criteria.uids, &messages, &criteria.folder)?;
    if let Some(account) = account_name {
        for msg in &mut messages {
            msg.account = Some(account.to_string());
        }
    }

    let planned_messages = action_messages(&messages, &criteria.folder);

    if messages.is_empty() {
        if json {
            return Ok(Some(MoveReceipt {
                action: action.to_string(),
                account: account_name.map(str::to_string),
                dry_run,
                destination: dest.as_str().to_string(),
                matched: 0,
                moved: 0,
                vanished: 0,
                messages: Vec::new(),
            }));
        }
        println!("No messages match the criteria.");
        return Ok(None);
    }

    if !json {
        display_messages_with_folder(&messages, criteria.all_folders);
    }

    if dry_run {
        if json {
            let matched = planned_messages.len();
            return Ok(Some(MoveReceipt {
                action: action.to_string(),
                account: account_name.map(str::to_string),
                dry_run: true,
                destination: dest.as_str().to_string(),
                matched,
                moved: 0,
                vanished: 0,
                messages: planned_messages,
            }));
        }
        println!(
            "Dry run: {} message(s) would be moved to {safe_dest}.",
            messages.len()
        );
        return Ok(None);
    }

    // Validate every row's mailbox identity before any mutation.
    let groups = search::group_message_uids(&messages, None)?;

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
            return Ok(None);
        }
    }

    let sp = spinner(&format!("Moving to {safe_dest}..."));

    let mut total = 0usize;
    let mut acted: HashSet<(String, u32)> = HashSet::new();
    for (folder, (uid_validity, uids)) in &groups {
        let failed = |total: usize| {
            format!(
                "Failed to move messages from '{}' to '{safe_dest}' ({total} already moved)",
                sanitize_folder_name(folder)
            )
        };
        let mut mailbox = session
            .select_verified(folder, *uid_validity)
            .with_context(|| failed(total))?;
        for chunk in &search::build_uid_set(uids) {
            let present = mailbox
                .existing_uids(chunk)
                .with_context(|| failed(total))?;
            for set in &search::build_uid_set(&present) {
                mailbox
                    .move_uids(set, &dest)
                    .with_context(|| failed(total))?;
                total += search::uid_set_len(set);
            }
            acted.extend(
                present
                    .into_iter()
                    .map(|uid| (folder.as_str().to_string(), uid)),
            );
        }
    }
    sp.finish();

    if json {
        let matched = planned_messages.len();
        let moved_messages: Vec<ActionMessage> = planned_messages
            .into_iter()
            .filter(|m| acted.contains(&(m.folder.clone(), m.uid)))
            .collect();
        let moved = moved_messages.len();
        return Ok(Some(MoveReceipt {
            action: action.to_string(),
            account: account_name.map(str::to_string),
            dry_run: false,
            destination: dest.as_str().to_string(),
            matched,
            moved,
            vanished: matched.saturating_sub(moved),
            messages: moved_messages,
        }));
    }

    println!("Moved {total} message(s) to {safe_dest}.");
    report_vanished(messages.len(), total);
    Ok(None)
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
    search_and_move_with_receipt(
        session,
        criteria,
        trash_folder,
        "delete",
        yes,
        dry_run,
        false,
        account_name,
    )?;
    Ok(())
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
            unanswered: false,
            draft: false,
            message_id: None,
            thread: None,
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

    #[test]
    fn move_receipt_guard_rejects_json_without_yes_or_dry_run() {
        let (mut session, server) = scripted_delete_session("IMAP4rev1 MOVE", |_, _| {});
        let err = search_and_move_with_receipt(
            &mut session,
            &mut criteria(),
            "Trash",
            "delete",
            false,
            false,
            true,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--json requires --yes or --dry-run"), "{err}");
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn move_receipt_serializes_optional_account_and_raw_utf7_names() {
        let unnamed = MoveReceipt {
            action: "delete".to_string(),
            account: None,
            dry_run: true,
            destination: "Caf&AOk-".to_string(),
            matched: 1,
            moved: 0,
            vanished: 0,
            messages: vec![ActionMessage {
                folder: "Work/&AOk-".to_string(),
                uid: 42,
            }],
        };
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&unnamed).unwrap()).unwrap();
        let object = value.as_object().unwrap();
        assert!(!object.contains_key("account"));
        assert_eq!(object["action"], "delete");
        assert_eq!(object["dry_run"], true);
        assert_eq!(object["destination"], "Caf&AOk-");
        assert_eq!(object["matched"], 1);
        assert_eq!(object["moved"], 0);
        assert_eq!(object["vanished"], 0);
        assert_eq!(object["messages"][0]["folder"], "Work/&AOk-");
        assert_eq!(object["messages"][0]["uid"], 42);

        let named = MoveReceipt {
            action: "move".to_string(),
            account: Some("work".to_string()),
            dry_run: false,
            destination: "Archive".to_string(),
            matched: 3,
            moved: 2,
            vanished: 1,
            messages: vec![
                ActionMessage {
                    folder: "INBOX".to_string(),
                    uid: 1,
                },
                ActionMessage {
                    folder: "INBOX".to_string(),
                    uid: 2,
                },
            ],
        };
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&named).unwrap()).unwrap();
        assert_eq!(value["account"], "work");
        assert_eq!(value["action"], "move");
        assert_eq!(value["dry_run"], false);
        assert_eq!(value["matched"], 3);
        assert_eq!(value["moved"], 2);
        assert_eq!(value["vanished"], 1);
        assert_eq!(value["messages"].as_array().unwrap().len(), 2);
    }
}
