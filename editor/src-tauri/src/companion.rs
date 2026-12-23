// SPDX-License-Identifier: Apache-2.0
//! What the separately installed OpenStage programs that Author can open for one edit have in common.
//!
//! Avatar (avatar.rs) and Explainer (explainer.rs) each have their own installer and releases. Author finds the program, checks that it is
//! OpenStage's own (companion/trust.rs), gives it a private folder for one job (companion/sessions.rs) and waits for it to close.
use std::path::Path;

pub(crate) mod sessions;
pub(crate) mod trust;

pub(crate) struct Program {
    pub(crate) name: &'static str,
    /// The folder in the temporary folder that holds this program's sessions.
    pub(crate) area: &'static str,
    /// How each session's name starts. Two numbers follow.
    pub(crate) prefix: &'static str,
    /// Where the program's installer records its folder, for a release and for a trial.
    pub(crate) key: &'static str,
    pub(crate) trial_key: &'static str,
}

pub(crate) const AVATAR: Program = Program {
    name: "Avatar",
    area: "OpenStage-Avatar-Sessions",
    prefix: "avatar-",
    key: r"Software\OpenStage\Avatar",
    trial_key: r"Software\OpenStage\Avatar Trial",
};

pub(crate) const EXPLAINER: Program = Program {
    name: "Explainer",
    area: "OpenStage-Explainer-Sessions",
    prefix: "explainer-",
    key: r"Software\OpenStage\Explainer",
    trial_key: r"Software\OpenStage\Explainer Trial",
};

/// The two numbers after the prefix, when the name has exactly them. File names and session names are both made this way.
pub(crate) fn numbered(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).and_then(|s| s.split_once('-')).is_some_and(|(a, b)| {
        [a, b].iter().all(|p| !p.is_empty() && p.len() <= 24 && p.bytes().all(|c| c.is_ascii_digit()))
    })
}

/// The edit still belongs to the project the author has open.
pub(crate) fn current(project: &Path) -> Result<(), String> {
    if super::open_project_dir().as_deref() != Some(project) || !project.join("project.json").is_file() {
        return Err("The active project changed. Reopen the intended slide.".into());
    }
    Ok(())
}
