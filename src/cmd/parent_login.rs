//! The user-run CLI's rule for a 1Password login saved for a parent domain:
//! ask first on a terminal, refuse otherwise. The library lookups never use
//! such a login on their own; this is the one place a CLI path may.

use std::io::{BufRead, IsTerminal};

use anyhow::Result;
use nab::auth::{HostCheck, SavedLogin};

/// The first login that may be used for the visited URL: an exact-host login
/// as is, a parent-domain login only after the user agrees at a terminal.
pub fn choose(logins: Vec<SavedLogin>) -> Result<Option<SavedLogin>> {
    let Some(login) = logins.into_iter().next() else {
        return Ok(None);
    };
    allow(login.host_check(), ask_on_terminal)?;
    Ok(Some(login))
}

/// `Ok` when the login's host check lets it be used, else the refusal.
/// `confirm(saved_host, visited_host)` is asked only for a parent domain.
fn allow(_check: &HostCheck, _confirm: impl FnOnce(&str, &str) -> bool) -> Result<()> {
    // Stub (MIK-11345 RED): uses every login, never asks, never refuses.
    Ok(())
}

/// Whether an answer to the prompt agrees: only a terminal can agree, and
/// only with `y` or `yes`.
fn decide(_is_tty: bool, answer: Option<&str>) -> bool {
    // Stub (MIK-11345 RED): any answer agrees.
    answer.is_some()
}

fn ask_on_terminal(saved_host: &str, visited_host: &str) -> bool {
    let is_tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !is_tty {
        return false;
    }
    diag!("Use the 1Password login saved for {saved_host} on {visited_host}? [y/N]");
    let mut line = String::new();
    let answer = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .ok()
        .map(|_| line);
    decide(is_tty, answer.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> HostCheck {
        HostCheck::Confirm {
            saved_host: "github.com".into(),
            visited_host: "gist.github.com".into(),
        }
    }

    #[test]
    fn exact_login_is_used_without_asking() {
        assert!(allow(&HostCheck::Exact, |_, _| panic!("asked")).is_ok());
    }

    #[test]
    fn parent_login_without_confirmation_is_refused_naming_both_hosts() {
        let err = allow(&parent(), |_, _| false).unwrap_err().to_string();
        assert!(err.contains("github.com"), "{err}");
        assert!(err.contains("gist.github.com"), "{err}");
    }

    #[test]
    fn parent_login_with_confirmation_is_used() {
        let mut asked = None;
        let used = allow(&parent(), |saved, visited| {
            asked = Some((saved.to_owned(), visited.to_owned()));
            true
        });
        assert!(used.is_ok());
        assert_eq!(
            asked,
            Some(("github.com".to_owned(), "gist.github.com".to_owned()))
        );
    }

    #[test]
    fn only_a_terminal_yes_agrees() {
        assert!(decide(true, Some("y\n")));
        assert!(decide(true, Some(" YES ")));
        assert!(!decide(true, Some("\n")));
        assert!(!decide(true, Some("n")));
        assert!(!decide(true, None));
        assert!(!decide(false, Some("y")));
    }
}
