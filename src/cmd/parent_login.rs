//! The user-run CLI's rule for a 1Password login saved for a parent domain:
//! ask first on a terminal, refuse otherwise. The library lookups never use
//! such a login on their own; this is the one place a CLI path may.

use std::io::{BufRead, IsTerminal};

use anyhow::{Result, bail};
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
fn allow(check: &HostCheck, confirm: impl FnOnce(&str, &str) -> bool) -> Result<()> {
    match check {
        HostCheck::Exact => Ok(()),
        HostCheck::Confirm {
            saved_host,
            visited_host,
        } => {
            if confirm(saved_host, visited_host) {
                Ok(())
            } else {
                bail!(
                    "The 1Password login is saved for {saved_host}, not {visited_host}. \
                     Run nab at a terminal to confirm using it, or save a login for \
                     {visited_host}."
                )
            }
        }
    }
}

/// Whether an answer to the prompt agrees: only a terminal can agree, and
/// only with `y` or `yes`.
fn decide(is_tty: bool, answer: Option<&str>) -> bool {
    is_tty && answer.is_some_and(|a| matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Why no one-time code came from 1Password when the best login is saved for
/// another host. A code is generated only for an exact-host login, so there
/// is nothing to confirm; the user is told which login exists instead.
pub fn otp_elsewhere_note(check: &HostCheck) -> Option<String> {
    match check {
        HostCheck::Exact => None,
        HostCheck::Confirm {
            saved_host,
            visited_host,
        } => Some(format!(
            "A 1Password login is saved for {saved_host}, not {visited_host}. \
             nab generates its one-time code only for the host it is saved for; \
             save a login for {visited_host} to use it here."
        )),
    }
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
    fn otp_note_names_both_hosts_only_for_a_parent_login() {
        assert_eq!(otp_elsewhere_note(&HostCheck::Exact), None);
        let note = otp_elsewhere_note(&parent()).expect("note");
        assert!(note.contains("github.com"), "{note}");
        assert!(note.contains("gist.github.com"), "{note}");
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
