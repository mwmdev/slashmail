use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Maximum allowed IMAP timeout in seconds (24 hours).
pub const MAX_TIMEOUT_SECS: u64 = 86_400;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: Option<bool>,
    pub user: Option<String>,
    pub timeout: Option<u64>,
    pub sender: Option<String>,
    pub drafts_folder: Option<String>,
    pub draft_format: Option<crate::model::BodyFormat>,
    pub trash_folder: Option<String>,
    pub default_folder: Option<String>,
    pub default_account: Option<String>,
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub name: String,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: Option<bool>,
    pub user: Option<String>,
    pub pass_env: Option<String>,
    pub timeout: Option<u64>,
    pub sender: Option<String>,
    pub drafts_folder: Option<String>,
    pub draft_format: Option<crate::model::BodyFormat>,
    pub trash_folder: Option<String>,
    pub default_folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAccount {
    pub name: Option<String>,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub user: String,
    pub pass_env: Option<String>,
    pub timeout_secs: Option<u64>,
    pub sender: Option<String>,
    pub drafts_folder: Option<String>,
    pub draft_format: crate::model::BodyFormat,
    pub trash_folder: String,
    pub default_folder: String,
}

impl ResolvedAccount {
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.user)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSelector<'a> {
    Default,
    Named(&'a str),
    All,
}

#[derive(Debug, Default)]
pub struct ConnectionOverrides {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: Option<bool>,
    pub user: Option<String>,
    pub user_explicit: bool,
    pub timeout: Option<u64>,
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = match path {
            Some(p) => {
                // Explicit path must exist
                let content = std::fs::read_to_string(p)
                    .with_context(|| format!("Failed to read config file: {}", p.display()))?;
                return toml::from_str(&content)
                    .with_context(|| format!("Failed to parse config file: {}", p.display()));
            }
            None => match Self::default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Self::default()),
            },
        };

        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        toml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))
    }

    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("slashmail").join("config.toml"))
    }

    pub fn resolve_accounts(
        &self,
        selector: AccountSelector<'_>,
        overrides: &ConnectionOverrides,
    ) -> Result<Vec<ResolvedAccount>> {
        self.validate_accounts()?;
        if let Some(secs) = overrides.timeout {
            validate_timeout(secs, "Invalid '--timeout'")?;
        }

        match selector {
            AccountSelector::All => {
                self.reject_named_overrides(overrides)?;
                if self.accounts.is_empty() {
                    anyhow::bail!("--all-accounts requires at least one [[accounts]] entry");
                }
                self.accounts
                    .iter()
                    .map(|account| self.resolve_named_account(account, overrides.timeout))
                    .collect()
            }
            AccountSelector::Named(name) => {
                self.reject_named_overrides(overrides)?;
                let account = self
                    .accounts
                    .iter()
                    .find(|account| account.name == name)
                    .ok_or_else(|| anyhow::anyhow!("No account named '{name}' in config"))?;
                Ok(vec![self.resolve_named_account(account, overrides.timeout)?])
            }
            AccountSelector::Default => {
                if self.accounts.is_empty() {
                    Ok(vec![self.resolve_legacy_account(overrides)?])
                } else {
                    self.reject_named_overrides(overrides)?;
                    let account = if let Some(default_name) = &self.default_account {
                        self.accounts
                            .iter()
                            .find(|account| &account.name == default_name)
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "default_account '{default_name}' does not match any [[accounts]] entry"
                                )
                            })?
                    } else {
                        &self.accounts[0]
                    };
                    Ok(vec![self.resolve_named_account(account, overrides.timeout)?])
                }
            }
        }
    }

    fn validate_accounts(&self) -> Result<()> {
        if let Some(secs) = self.timeout {
            validate_timeout(secs, "Invalid top-level 'timeout'")?;
        }
        if !self.accounts.is_empty()
            && (self.host.is_some()
                || self.port.is_some()
                || self.tls.is_some()
                || self.user.is_some())
        {
            anyhow::bail!(
                "Top-level connection fields (host, port, tls, user) cannot be used with [[accounts]]; configure them inside each [[accounts]] entry"
            );
        }

        let mut names = HashSet::new();
        for account in &self.accounts {
            if let Some(secs) = account.timeout {
                validate_timeout(
                    secs,
                    &format!("Account '{}' has invalid 'timeout'", account.name),
                )?;
            }
            if account.name.is_empty() {
                anyhow::bail!("Account name cannot be empty");
            }
            if !is_valid_account_name(&account.name) {
                anyhow::bail!(
                    "Invalid account name '{}'. Use only letters, numbers, dot, underscore, or hyphen.",
                    account.name
                );
            }
            if !names.insert(account.name.clone()) {
                anyhow::bail!("Duplicate account name '{}'", account.name);
            }
            if account.host.as_deref().unwrap_or("").trim().is_empty() {
                anyhow::bail!(
                    "Account '{}' is missing required field 'host'",
                    account.name
                );
            }
            if account.user.as_deref().unwrap_or("").trim().is_empty() {
                anyhow::bail!(
                    "Account '{}' is missing required field 'user'",
                    account.name
                );
            }
            if account
                .pass_env
                .as_deref()
                .is_some_and(|env| env.trim().is_empty())
            {
                anyhow::bail!(
                    "Account '{}' has empty 'pass_env'; omit it or set an environment variable name",
                    account.name
                );
            }
        }

        if let Some(default_name) = &self.default_account {
            if self.accounts.is_empty() {
                anyhow::bail!("default_account is set but no [[accounts]] entries exist");
            }
            if !self
                .accounts
                .iter()
                .any(|account| &account.name == default_name)
            {
                anyhow::bail!(
                    "default_account '{default_name}' does not match any [[accounts]] entry"
                );
            }
        }

        Ok(())
    }

    fn reject_named_overrides(&self, overrides: &ConnectionOverrides) -> Result<()> {
        if overrides.host.is_some()
            || overrides.port.is_some()
            || overrides.tls.is_some()
            || overrides.user_explicit
        {
            anyhow::bail!(
                "Connection overrides (--host, --port, --tls, -u/--user) cannot be used with named accounts"
            );
        }
        Ok(())
    }

    fn resolve_named_account(
        &self,
        account: &AccountConfig,
        cli_timeout: Option<u64>,
    ) -> Result<ResolvedAccount> {
        let tls = account.tls.unwrap_or(false);
        let port = account.port.unwrap_or(if tls { 993 } else { 1143 });
        let host = account.host.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "Account '{}' is missing required field 'host'",
                account.name
            )
        })?;
        let user = account.user.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "Account '{}' is missing required field 'user'",
                account.name
            )
        })?;

        Ok(ResolvedAccount {
            name: Some(account.name.clone()),
            host,
            port,
            tls,
            user,
            pass_env: account.pass_env.clone(),
            timeout_secs: cli_timeout.or(account.timeout).or(self.timeout),
            sender: account.sender.clone().or_else(|| self.sender.clone()),
            drafts_folder: account
                .drafts_folder
                .clone()
                .or_else(|| self.drafts_folder.clone()),
            draft_format: account
                .draft_format
                .or(self.draft_format)
                .unwrap_or_default(),
            trash_folder: account
                .trash_folder
                .clone()
                .or_else(|| self.trash_folder.clone())
                .unwrap_or_else(|| "Trash".to_string()),
            default_folder: account
                .default_folder
                .clone()
                .or_else(|| self.default_folder.clone())
                .unwrap_or_else(|| "INBOX".to_string()),
        })
    }

    fn resolve_legacy_account(&self, overrides: &ConnectionOverrides) -> Result<ResolvedAccount> {
        let tls = overrides.tls.or(self.tls).unwrap_or(false);
        let host = overrides
            .host
            .clone()
            .or_else(|| self.host.clone())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        if host.trim().is_empty() {
            anyhow::bail!("IMAP host cannot be empty");
        }
        let port = overrides
            .port
            .or(self.port)
            .unwrap_or(if tls { 993 } else { 1143 });
        let user = overrides
            .user
            .clone()
            .or_else(|| self.user.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("IMAP username required (use -u/--user or SLASHMAIL_USER env)")
            })?;
        if user.trim().is_empty() {
            anyhow::bail!("IMAP username cannot be empty (use -u/--user or SLASHMAIL_USER env)");
        }

        Ok(ResolvedAccount {
            name: None,
            host,
            port,
            tls,
            user,
            pass_env: None,
            timeout_secs: overrides.timeout.or(self.timeout),
            sender: self.sender.clone(),
            drafts_folder: self.drafts_folder.clone(),
            draft_format: self.draft_format.unwrap_or_default(),
            trash_folder: self
                .trash_folder
                .clone()
                .unwrap_or_else(|| "Trash".to_string()),
            default_folder: self
                .default_folder
                .clone()
                .unwrap_or_else(|| "INBOX".to_string()),
        })
    }
}

fn validate_timeout(secs: u64, context: &str) -> Result<()> {
    if secs == 0 || secs > MAX_TIMEOUT_SECS {
        anyhow::bail!("{context} must be between 1 and {MAX_TIMEOUT_SECS} seconds (got {secs})");
    }
    Ok(())
}

fn is_valid_account_name(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_full_config() {
        let toml = r#"
            host = "imap.example.com"
            port = 993
            tls = true
            user = "alice@example.com"
            sender = "Alice Example <alice@example.com>"
            drafts_folder = "[Gmail]/Drafts"
            trash_folder = "[Gmail]/Trash"
            default_folder = "INBOX"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.host.as_deref(), Some("imap.example.com"));
        assert_eq!(config.port, Some(993));
        assert_eq!(config.tls, Some(true));
        assert_eq!(config.user.as_deref(), Some("alice@example.com"));
        assert_eq!(
            config.sender.as_deref(),
            Some("Alice Example <alice@example.com>")
        );
        assert_eq!(config.drafts_folder.as_deref(), Some("[Gmail]/Drafts"));
        assert_eq!(config.trash_folder.as_deref(), Some("[Gmail]/Trash"));
        assert_eq!(config.default_folder.as_deref(), Some("INBOX"));
        assert!(config.accounts.is_empty());
    }

    #[test]
    fn parse_partial_config() {
        let toml = r#"
            host = "mail.example.com"
            tls = true
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.host.as_deref(), Some("mail.example.com"));
        assert_eq!(config.port, None);
        assert_eq!(config.tls, Some(true));
        assert_eq!(config.user, None);
        assert_eq!(config.sender, None);
        assert_eq!(config.drafts_folder, None);
    }

    #[test]
    fn parse_empty_config() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.host.is_none());
        assert!(config.port.is_none());
        assert!(config.tls.is_none());
        assert!(config.user.is_none());
        assert!(config.sender.is_none());
        assert!(config.drafts_folder.is_none());
        assert!(config.accounts.is_empty());
    }

    #[test]
    fn load_none_does_not_error() {
        // Should succeed whether or not a config file exists at the default path
        Config::load(None).unwrap();
    }

    #[test]
    fn explicit_missing_file_errors() {
        let result = Config::load(Some(Path::new("/nonexistent/config.toml")));
        assert!(result.is_err());
    }

    #[test]
    fn parse_multi_account_config() {
        let toml = r#"
            default_account = "personal"

            [[accounts]]
            name = "personal"
            host = "imap.example.com"
            port = 993
            tls = true
            user = "alice@example.com"
            pass_env = "SLASHMAIL_PERSONAL_PASS"

            [[accounts]]
            name = "work"
            host = "imap.work.test"
            user = "alice@work.test"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.accounts.len(), 2);
        assert_eq!(config.default_account.as_deref(), Some("personal"));
        assert_eq!(
            config.accounts[0].pass_env.as_deref(),
            Some("SLASHMAIL_PERSONAL_PASS")
        );
    }

    #[test]
    fn resolve_default_named_account() {
        let toml = r#"
            default_account = "work"
            default_folder = "Inbox"
            trash_folder = "Deleted"

            [[accounts]]
            name = "personal"
            host = "imap.example.com"
            user = "alice@example.com"

            [[accounts]]
            name = "work"
            host = "imap.work.test"
            port = 993
            tls = true
            user = "alice@work.test"
            default_folder = "Work"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let accounts = config
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name.as_deref(), Some("work"));
        assert_eq!(accounts[0].port, 993);
        assert!(accounts[0].tls);
        assert_eq!(accounts[0].default_folder, "Work");
        assert_eq!(accounts[0].trash_folder, "Deleted");
    }

    #[test]
    fn resolve_named_accounts_prefers_account_draft_values_then_top_level() {
        let toml = r#"
            sender = "Top Level <top@example.com>"
            drafts_folder = "Top Drafts"

            [[accounts]]
            name = "overridden"
            host = "imap.example.com"
            user = "opaque-login"
            sender = "Account Sender <account@example.com>"
            drafts_folder = "Account Drafts"

            [[accounts]]
            name = "inherited"
            host = "imap.example.com"
            user = "another-opaque-login"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let accounts = config
            .resolve_accounts(AccountSelector::All, &ConnectionOverrides::default())
            .unwrap();

        assert_eq!(
            accounts[0].sender.as_deref(),
            Some("Account Sender <account@example.com>")
        );
        assert_eq!(accounts[0].drafts_folder.as_deref(), Some("Account Drafts"));
        assert_eq!(
            accounts[1].sender.as_deref(),
            Some("Top Level <top@example.com>")
        );
        assert_eq!(accounts[1].drafts_folder.as_deref(), Some("Top Drafts"));
    }

    #[test]
    fn named_account_draft_format_overrides_top_level() {
        use crate::model::BodyFormat::{Html, Plain};
        let toml = r#"
            draft_format = "html"

            [[accounts]]
            name = "a"
            host = "imap.example.com"
            user = "opaque-login"
            draft_format = "plain"

            [[accounts]]
            name = "b"
            host = "imap.example.com"
            user = "another-opaque-login"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let accounts = config
            .resolve_accounts(AccountSelector::All, &ConnectionOverrides::default())
            .unwrap();
        assert_eq!(accounts[0].draft_format, Plain);
        assert_eq!(accounts[1].draft_format, Html);
    }

    #[test]
    fn draft_format_defaults_to_plain_and_rejects_unknown_values() {
        let config: Config = toml::from_str("user = \"opaque-login\"").unwrap();
        let account = config
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(account.draft_format, crate::model::BodyFormat::Plain);
        assert!(toml::from_str::<Config>("draft_format = \"htm\"").is_err());
    }

    #[test]
    fn resolve_legacy_account_carries_optional_draft_values_for_non_email_login() {
        let toml = r#"
            user = "opaque-login"
            sender = "Alice Example <alice@example.com>"
            drafts_folder = "Saved Drafts"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let account = config
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .unwrap()
            .pop()
            .unwrap();

        assert_eq!(account.user, "opaque-login");
        assert_eq!(
            account.sender.as_deref(),
            Some("Alice Example <alice@example.com>")
        );
        assert_eq!(account.drafts_folder.as_deref(), Some("Saved Drafts"));
    }

    #[test]
    fn resolve_accounts_without_draft_values_remains_valid() {
        let toml = r#"
            [[accounts]]
            name = "legacy"
            host = "imap.example.com"
            user = "opaque-login"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let account = config
            .resolve_accounts(
                AccountSelector::Named("legacy"),
                &ConnectionOverrides::default(),
            )
            .unwrap()
            .pop()
            .unwrap();

        assert_eq!(account.user, "opaque-login");
        assert_eq!(account.sender, None);
        assert_eq!(account.drafts_folder, None);
    }

    #[test]
    fn resolve_all_accounts() {
        let toml = r#"
            [[accounts]]
            name = "a"
            host = "imap.a.test"
            user = "a@test"

            [[accounts]]
            name = "b"
            host = "imap.b.test"
            user = "b@test"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let accounts = config
            .resolve_accounts(AccountSelector::All, &ConnectionOverrides::default())
            .unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].name.as_deref(), Some("a"));
        assert_eq!(accounts[1].name.as_deref(), Some("b"));
    }

    #[test]
    fn resolve_legacy_account_uses_overrides() {
        let config: Config = toml::from_str("").unwrap();
        let overrides = ConnectionOverrides {
            host: Some("mail.test".into()),
            port: Some(1993),
            tls: Some(true),
            user: Some("me@test".into()),
            user_explicit: true,
            timeout: None,
        };
        let accounts = config
            .resolve_accounts(AccountSelector::Default, &overrides)
            .unwrap();
        assert_eq!(
            accounts[0],
            ResolvedAccount {
                name: None,
                host: "mail.test".into(),
                port: 1993,
                tls: true,
                user: "me@test".into(),
                pass_env: None,
                timeout_secs: None,
                sender: None,
                drafts_folder: None,
                draft_format: crate::model::BodyFormat::Plain,
                trash_folder: "Trash".into(),
                default_folder: "INBOX".into(),
            }
        );
    }

    #[test]
    fn duplicate_account_names_error() {
        let toml = r#"
            [[accounts]]
            name = "dup"
            host = "imap.a.test"
            user = "a@test"

            [[accounts]]
            name = "dup"
            host = "imap.b.test"
            user = "b@test"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let result = config.resolve_accounts(AccountSelector::All, &ConnectionOverrides::default());
        assert!(result.is_err());
    }

    #[test]
    fn invalid_default_account_errors() {
        let toml = r#"
            default_account = "missing"

            [[accounts]]
            name = "personal"
            host = "imap.example.com"
            user = "alice@example.com"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let result =
            config.resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default());
        assert!(result.is_err());
    }

    #[test]
    fn named_accounts_reject_connection_overrides() {
        let toml = r#"
            [[accounts]]
            name = "personal"
            host = "imap.example.com"
            user = "alice@example.com"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let overrides = ConnectionOverrides {
            host: Some("other.test".into()),
            ..ConnectionOverrides::default()
        };
        let result = config.resolve_accounts(AccountSelector::Default, &overrides);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_account_name_errors() {
        let toml = r#"
            [[accounts]]
            name = "bad name"
            host = "imap.example.com"
            user = "alice@example.com"
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let result = config.resolve_accounts(AccountSelector::All, &ConnectionOverrides::default());
        assert!(result.is_err());
    }

    #[test]
    fn unknown_draft_configuration_field_is_rejected() {
        let top_level = toml::from_str::<Config>("draft_folder = \"Drafts\"");
        assert!(top_level.is_err());

        let account = toml::from_str::<Config>(
            r#"
                [[accounts]]
                name = "personal"
                host = "imap.example.com"
                user = "alice@example.com"
                draft_folder = "Drafts"
            "#,
        );
        assert!(account.is_err());
    }

    #[test]
    fn top_level_connection_fields_cannot_coexist_with_accounts() {
        for field in [
            "host = \"imap.example.com\"",
            "port = 993",
            "tls = true",
            "user = \"alice@example.com\"",
        ] {
            let toml = format!(
                "{field}\n\n[[accounts]]\nname = \"work\"\nhost = \"imap.work.test\"\nuser = \"alice@work.test\"\n"
            );
            let config: Config = toml::from_str(&toml).unwrap();
            let err = config
                .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
                .unwrap_err();
            assert!(
                err.to_string().contains("Top-level connection fields"),
                "{field}: {err}"
            );
        }
    }

    #[test]
    fn empty_legacy_host_user_and_empty_pass_env_are_rejected() {
        let empty_host: Config = toml::from_str("host = \"\"\nuser = \"alice\"").unwrap();
        assert!(empty_host
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .is_err());

        let empty_user: Config = toml::from_str("user = \"   \"").unwrap();
        assert!(empty_user
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .is_err());

        let empty_pass_env: Config = toml::from_str(
            r#"
                [[accounts]]
                name = "work"
                host = "imap.work.test"
                user = "alice@work.test"
                pass_env = ""
            "#,
        )
        .unwrap();
        let err = empty_pass_env
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .unwrap_err();
        assert!(err.to_string().contains("pass_env"));
    }

    #[test]
    fn timeout_precedence_cli_then_account_then_top_level_and_allowed_with_named_accounts() {
        let toml = r#"
            timeout = 45

            [[accounts]]
            name = "default_timeout"
            host = "imap.a.test"
            user = "a@test"

            [[accounts]]
            name = "custom_timeout"
            host = "imap.b.test"
            user = "b@test"
            timeout = 120
        "#;
        let config: Config = toml::from_str(toml).unwrap();
        let resolved = config
            .resolve_accounts(AccountSelector::All, &ConnectionOverrides::default())
            .unwrap();
        assert_eq!(resolved[0].timeout_secs, Some(45));
        assert_eq!(resolved[1].timeout_secs, Some(120));

        let cli_override = ConnectionOverrides {
            timeout: Some(5),
            ..ConnectionOverrides::default()
        };
        let resolved = config
            .resolve_accounts(AccountSelector::All, &cli_override)
            .unwrap();
        assert_eq!(resolved[0].timeout_secs, Some(5));
        assert_eq!(resolved[1].timeout_secs, Some(5));

        let named = config
            .resolve_accounts(AccountSelector::Named("custom_timeout"), &cli_override)
            .unwrap();
        assert_eq!(named[0].timeout_secs, Some(5));

        let bare: Config = toml::from_str("user = \"alice\"").unwrap();
        let resolved = bare
            .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
            .unwrap();
        assert_eq!(resolved[0].timeout_secs, None);
    }

    #[test]
    fn invalid_timeout_values_are_rejected() {
        for bad in [0, MAX_TIMEOUT_SECS + 1] {
            let top: Config =
                toml::from_str(&format!("timeout = {bad}\nuser = \"alice\"")).unwrap();
            let err = top
                .resolve_accounts(AccountSelector::Default, &ConnectionOverrides::default())
                .unwrap_err();
            assert!(
                err.to_string().contains("Invalid top-level 'timeout'"),
                "{bad}: {err}"
            );

            let acct: Config = toml::from_str(&format!(
                "[[accounts]]\nname = \"work\"\nhost = \"imap.work.test\"\nuser = \"a@work.test\"\ntimeout = {bad}\n"
            ))
            .unwrap();
            let err = acct
                .resolve_accounts(AccountSelector::All, &ConnectionOverrides::default())
                .unwrap_err();
            assert!(
                err.to_string().contains("invalid 'timeout'"),
                "{bad}: {err}"
            );

            let bare: Config = toml::from_str("user = \"alice\"").unwrap();
            let overrides = ConnectionOverrides {
                timeout: Some(bad),
                ..ConnectionOverrides::default()
            };
            let err = bare
                .resolve_accounts(AccountSelector::Default, &overrides)
                .unwrap_err();
            assert!(
                err.to_string().contains("Invalid '--timeout'"),
                "{bad}: {err}"
            );
        }
    }
}
