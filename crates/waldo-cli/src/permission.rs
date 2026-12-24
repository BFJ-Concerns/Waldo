//! `waldo permission`: what agents may use of the person's own without
//! asking, for the person to see and to change.
//!
//! It speaks to a person, so it prints sentences where the commands that
//! speak the controller's protocol print JSON. The permissions are files the
//! MCP server looks for at each request, so it needs no controller running.

use std::io;

use clap::ValueEnum;
use waldo_settings::{Permission, StandingPermissions};

/// What a permission is for, as the command names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Subject {
    /// Looking at and working on your desktop, with everything open there
    LiveDesktop,
    /// Your saved passwords and the accounts you are signed in to
    Accounts,
}

impl From<Subject> for Permission {
    fn from(subject: Subject) -> Self {
        match subject {
            Subject::LiveDesktop => Self::LiveDesktop,
            Subject::Accounts => Self::Accounts,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Rule {
    /// Agents ask you first
    Ask,
    /// Agents go ahead without asking
    Always,
}

/// Makes the change, where one is asked for, and says what holds now.
pub(crate) fn report(
    change: Option<(Subject, Rule)>,
    standing: &StandingPermissions,
) -> io::Result<String> {
    match change {
        Some((subject, Rule::Always)) => standing.give(subject.into())?,
        Some((subject, Rule::Ask)) => standing.take_back(subject.into())?,
        None => {}
    }
    let mut report = String::new();
    for (permission, thing) in [
        (Permission::LiveDesktop, "look at and work on your desktop"),
        (
            Permission::Accounts,
            "use your saved passwords and the accounts you are signed in to",
        ),
    ] {
        report.push_str(&if standing.is_given(permission)? {
            format!("Agents may {thing} without asking you.\n")
        } else {
            format!("Agents ask before they {thing}.\n")
        });
    }
    report.push_str(match change {
        Some((_, Rule::Ask)) => {
            "An agent you have already told yes for this once can go on until you quit the app it runs in. Tell it to stop, or quit that app, if you want it to.\n"
        }
        Some((_, Rule::Always)) => "",
        None => {
            "To change either: waldo permission live-desktop|accounts ask|always\n"
        }
    });
    Ok(report)
}
