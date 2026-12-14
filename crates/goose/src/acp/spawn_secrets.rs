//! Secrets an ACP agent is started with, read from where the user keeps them.
//!
//! Settings hold only a reference such as `op://vault/item/field`. The value is
//! read with the 1Password CLI the first time an agent needs it and kept in
//! memory for the life of the process, so the unlock prompt appears once per
//! launch rather than once per chat, and the secret never lands in
//! `config.yaml`.
//!
//! With `GOOSE_OP_SERVICE_ACCOUNT_KEYCHAIN_ITEM` naming a login-keychain item
//! that holds a 1Password service-account token, references are read with that
//! token instead, so nothing waits for an unlock.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::config::search_path::SearchPaths;
use crate::config::Config;

pub(crate) const ONEPASSWORD_SCHEME: &str = "op://";
const ONEPASSWORD_CLI: &str = "op";
pub(crate) const SERVICE_ACCOUNT_KEYCHAIN_ITEM_KEY: &str = "GOOSE_OP_SERVICE_ACCOUNT_KEYCHAIN_ITEM";
const SERVICE_ACCOUNT_TOKEN_ENV: &str = "OP_SERVICE_ACCOUNT_TOKEN";
const SECURITY_CLI: &str = "/usr/bin/security";

static RESOLVED: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Turns `(variable, reference)` pairs into `(variable, value)` pairs.
///
/// Reading blocks while 1Password asks to unlock, which happens at most once
/// per reference per process.
pub fn resolve_env(pairs: Vec<(String, String)>) -> Result<Vec<(String, String)>> {
    pairs
        .into_iter()
        .map(|(variable, reference)| Ok((variable, resolve(&reference)?)))
        .collect()
}

pub(crate) fn resolve(reference: &str) -> Result<String> {
    if let Some(value) = cache().get(reference) {
        return Ok(value.clone());
    }
    let value = read(reference)?;
    cache().insert(reference.to_string(), value.clone());
    Ok(value)
}

fn cache() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    RESOLVED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read(reference: &str) -> Result<String> {
    if !reference.starts_with(ONEPASSWORD_SCHEME) {
        bail!("Cannot read secret reference {reference}: only {ONEPASSWORD_SCHEME} references are supported");
    }
    let op = SearchPaths::builder()
        .resolve(ONEPASSWORD_CLI)
        .context("The 1Password CLI (op) is needed to read this account's token")?;
    let token = service_account_token()?;
    let output = op_read_command(&op, reference, token.as_deref())
        .output()
        .context("Failed to run the 1Password CLI")?;
    if !output.status.success() {
        bail!(
            "1Password could not read {reference}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let value = String::from_utf8(output.stdout)
        .with_context(|| format!("{reference} is not valid UTF-8"))?;
    let value = value.trim();
    if value.is_empty() {
        bail!("{reference} is empty");
    }
    Ok(value.to_string())
}

fn op_read_command(op: &Path, reference: &str, service_account_token: Option<&str>) -> Command {
    let mut command = Command::new(op);
    command.args(["read", "--no-newline", reference]);
    if let Some(token) = service_account_token {
        command.env(SERVICE_ACCOUNT_TOKEN_ENV, token);
    }
    command
}

/// Read through Apple's `security` tool rather than the keychain API: goose's
/// ad-hoc signature changes with every build, so its own keychain reads would
/// prompt again after each rebuild.
fn service_account_token() -> Result<Option<String>> {
    let Some(item) = Config::global()
        .get_param::<String>(SERVICE_ACCOUNT_KEYCHAIN_ITEM_KEY)
        .ok()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
    else {
        return Ok(None);
    };
    let output = Command::new(SECURITY_CLI)
        .args(["find-generic-password", "-s", &item, "-w"])
        .output()
        .context("Failed to run the macOS security tool")?;
    if !output.status.success() {
        bail!(
            "The login keychain has no readable item {item} for {SERVICE_ACCOUNT_KEYCHAIN_ITEM_KEY}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let token = String::from_utf8(output.stdout)
        .with_context(|| format!("Keychain item {item} is not valid UTF-8"))?;
    let token = token.trim();
    if token.is_empty() {
        bail!("Keychain item {item} is empty");
    }
    Ok(Some(token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_env(command: &Command) -> Option<String> {
        command
            .get_envs()
            .find(|(name, _)| *name == SERVICE_ACCOUNT_TOKEN_ENV)
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned())
    }

    #[test]
    fn a_service_account_token_reaches_only_the_op_read() {
        let op = Path::new("/usr/local/bin/op");

        let with_token = op_read_command(op, "op://vault/item/key", Some("ops_token"));
        assert_eq!(token_env(&with_token).as_deref(), Some("ops_token"));
        assert_eq!(
            with_token.get_args().collect::<Vec<_>>(),
            ["read", "--no-newline", "op://vault/item/key"]
        );

        let without_token = op_read_command(op, "op://vault/item/key", None);
        assert_eq!(token_env(&without_token), None);
    }

    #[test]
    fn only_onepassword_references_are_read() {
        let error = resolve_env(vec![(
            "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
            "sk-ant-oat01-literal".to_string(),
        )])
        .unwrap_err();

        assert!(error.to_string().contains("op://"));
    }

    #[test]
    fn a_resolved_reference_is_not_read_again() {
        cache().insert("op://test/cached/token".to_string(), "value".to_string());

        let env = resolve_env(vec![(
            "TOKEN".to_string(),
            "op://test/cached/token".to_string(),
        )])
        .unwrap();

        assert_eq!(env, vec![("TOKEN".to_string(), "value".to_string())]);
    }
}
