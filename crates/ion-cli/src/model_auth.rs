//! Non-secret labels shared by model inventory and terminal selection.
use ion_app::{CredentialStatus, ModelChoice};

pub(crate) fn source(status: &CredentialStatus) -> String {
    match status {
        CredentialStatus::Environment(name) => format!("env: {name}"),
        CredentialStatus::Saved => "saved key".into(),
        CredentialStatus::Missing => "no key".into(),
    }
}

pub(crate) fn choice_label(choice: &ModelChoice) -> String {
    let source = if choice.is_ready() && choice.credential == CredentialStatus::Missing {
        "no key needed".into()
    } else {
        source(&choice.credential)
    };
    if choice.selected.is_custom() {
        format!("custom · {source}")
    } else {
        source
    }
}
