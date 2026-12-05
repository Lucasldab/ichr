//! Background jobs the TUI is tracking: launches, loader installs, mod
//! installs, modpack imports, pack installs and the add-account sign-in.
//!
//! Each job is keyed by what it works on ([`JobKey`]) and holds the
//! cancellation token its task watches. The reducer starts a job when the
//! effect executor reports the token (`LaunchJobStarted`,
//! `LoaderInstallStarted`, ...), asks [`Jobs::is_running`] to refuse a
//! second job on the same key, and finishes or cancels it when the job
//! reports back.
//!
//! Interface:
//!  - [`Jobs::start`] records a job, replacing (without cancelling) any
//!    earlier token under the same key.
//!  - [`Jobs::is_running`] is the "already running?" guard.
//!  - [`Jobs::finish`] forgets a job that ended on its own; the token is
//!    left alone.
//!  - [`Jobs::cancel`] cancels the token and forgets the job.
//!  - [`Jobs::request_cancel`] cancels the token but keeps the job until
//!    it reports its own end (used to stop a running game: the exit event
//!    finishes the job).
//!  - [`Jobs::finish_kind`] / [`Jobs::cancel_kind`] act on every job of one
//!    kind (the modpack import is keyed by a slug the import may not have
//!    assigned yet).

use std::collections::HashMap;

use tokio_util::sync::CancellationToken;

use crate::packs::kind::PackKind;

/// What a background job works on. At most one job runs per key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JobKey {
    /// A running game for the instance `slug`.
    Launch(String),
    /// A loader install into the instance `slug`.
    Loader(String),
    /// A mod install (Modrinth or CurseForge) into the instance `slug`.
    Mod(String),
    /// A modpack import creating the instance `slug`.
    Modpack(String),
    /// A resource / shader pack install into the instance `slug`, one per
    /// pack (`project`: the Modrinth project id, or the dropped file's path)
    /// so several packs can install at once. The reducer starts it when the
    /// install is requested; every way the install ends finishes it. Its
    /// token is only cancelled through [`Jobs::cancel`], which forgets the
    /// job too, so a cancelled install cannot leave the guard stuck even
    /// though the task manager drops a cancelled body before it can report.
    Pack(String, PackKind, String),
    /// The device-code sign-in for a new account.
    AddAccount,
}

/// Kind of a [`JobKey`], for the operations that span every job of a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Launch,
    Loader,
    Mod,
    Modpack,
    Pack,
    AddAccount,
}

impl JobKey {
    pub fn kind(&self) -> JobKind {
        match self {
            JobKey::Launch(_) => JobKind::Launch,
            JobKey::Loader(_) => JobKind::Loader,
            JobKey::Mod(_) => JobKind::Mod,
            JobKey::Modpack(_) => JobKind::Modpack,
            JobKey::Pack(..) => JobKind::Pack,
            JobKey::AddAccount => JobKind::AddAccount,
        }
    }
}

/// The set of running background jobs.
#[derive(Debug, Default)]
pub struct Jobs {
    tokens: HashMap<JobKey, CancellationToken>,
}

impl Jobs {
    pub fn start(&mut self, key: JobKey, token: CancellationToken) {
        self.tokens.insert(key, token);
    }

    pub fn is_running(&self, key: &JobKey) -> bool {
        self.tokens.contains_key(key)
    }

    /// True when any pack install of `kind` is running for the instance `slug`.
    pub fn any_pack(&self, slug: &str, kind: PackKind) -> bool {
        self.tokens
            .keys()
            .any(|k| matches!(k, JobKey::Pack(s, k2, _) if s == slug && *k2 == kind))
    }

    /// True when no job of `kind` is running.
    pub fn none_of(&self, kind: JobKind) -> bool {
        !self.tokens.keys().any(|k| k.kind() == kind)
    }

    pub fn finish(&mut self, key: &JobKey) {
        self.tokens.remove(key);
    }

    /// Cancel and forget the job. Returns whether one was running.
    pub fn cancel(&mut self, key: &JobKey) -> bool {
        match self.tokens.remove(key) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Cancel the job's token but keep tracking it until it finishes.
    pub fn request_cancel(&self, key: &JobKey) {
        if let Some(token) = self.tokens.get(key) {
            token.cancel();
        }
    }

    pub fn finish_kind(&mut self, kind: JobKind) {
        self.tokens.retain(|k, _| k.kind() != kind);
    }

    pub fn cancel_kind(&mut self, kind: JobKind) {
        self.tokens.retain(|k, token| {
            if k.kind() == kind {
                token.cancel();
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(slug: &str) -> JobKey {
        JobKey::Launch(slug.into())
    }

    #[test]
    fn start_then_finish_leaves_the_token_alone() {
        let mut jobs = Jobs::default();
        let t = CancellationToken::new();
        jobs.start(launch("a"), t.clone());
        assert!(jobs.is_running(&launch("a")));
        assert!(!jobs.is_running(&launch("b")));
        jobs.finish(&launch("a"));
        assert!(!jobs.is_running(&launch("a")));
        assert!(!t.is_cancelled());
    }

    #[test]
    fn cancel_cancels_and_forgets() {
        let mut jobs = Jobs::default();
        let t = CancellationToken::new();
        jobs.start(JobKey::Loader("a".into()), t.clone());
        assert!(jobs.cancel(&JobKey::Loader("a".into())));
        assert!(t.is_cancelled());
        assert!(!jobs.is_running(&JobKey::Loader("a".into())));
        assert!(!jobs.cancel(&JobKey::Loader("a".into())));
    }

    #[test]
    fn request_cancel_keeps_the_job_until_it_finishes() {
        let mut jobs = Jobs::default();
        let t = CancellationToken::new();
        jobs.start(launch("a"), t.clone());
        jobs.request_cancel(&launch("a"));
        assert!(t.is_cancelled());
        assert!(jobs.is_running(&launch("a")));
        jobs.finish(&launch("a"));
        assert!(!jobs.is_running(&launch("a")));
    }

    #[test]
    fn keys_of_different_kinds_do_not_collide() {
        let mut jobs = Jobs::default();
        jobs.start(launch("a"), CancellationToken::new());
        assert!(!jobs.is_running(&JobKey::Mod("a".into())));
        assert!(!jobs.any_pack("a", PackKind::Resource));
        jobs.start(
            JobKey::Pack("a".into(), PackKind::Shader, "p".into()),
            CancellationToken::new(),
        );
        assert!(!jobs.any_pack("a", PackKind::Resource));
        assert!(jobs.any_pack("a", PackKind::Shader));
        assert!(!jobs.any_pack("b", PackKind::Shader));
    }

    #[test]
    fn pack_guard_holds_until_the_last_pack_of_the_kind_finishes() {
        let mut jobs = Jobs::default();
        let one = JobKey::Pack("a".into(), PackKind::Resource, "one".into());
        let two = JobKey::Pack("a".into(), PackKind::Resource, "two".into());
        jobs.start(one.clone(), CancellationToken::new());
        jobs.start(two.clone(), CancellationToken::new());
        jobs.finish(&one);
        assert!(
            jobs.any_pack("a", PackKind::Resource),
            "two is still installing"
        );
        jobs.finish(&two);
        assert!(!jobs.any_pack("a", PackKind::Resource));
    }

    #[test]
    fn start_replaces_without_cancelling() {
        let mut jobs = Jobs::default();
        let first = CancellationToken::new();
        let second = CancellationToken::new();
        jobs.start(JobKey::AddAccount, first.clone());
        jobs.start(JobKey::AddAccount, second.clone());
        assert!(!first.is_cancelled());
        jobs.cancel(&JobKey::AddAccount);
        assert!(second.is_cancelled());
        assert!(!first.is_cancelled());
    }

    #[test]
    fn kind_operations_touch_only_that_kind() {
        let mut jobs = Jobs::default();
        let pack_a = CancellationToken::new();
        let pack_b = CancellationToken::new();
        let game = CancellationToken::new();
        jobs.start(JobKey::Modpack("a".into()), pack_a.clone());
        jobs.start(JobKey::Modpack("b".into()), pack_b.clone());
        jobs.start(launch("a"), game.clone());
        assert!(!jobs.none_of(JobKind::Modpack));

        jobs.cancel_kind(JobKind::Modpack);
        assert!(pack_a.is_cancelled() && pack_b.is_cancelled());
        assert!(!game.is_cancelled());
        assert!(jobs.none_of(JobKind::Modpack));
        assert!(jobs.is_running(&launch("a")));

        jobs.start(JobKey::Modpack("c".into()), CancellationToken::new());
        jobs.finish_kind(JobKind::Modpack);
        assert!(jobs.none_of(JobKind::Modpack));
        assert!(jobs.is_running(&launch("a")));
    }
}
