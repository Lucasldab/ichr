//! Effect executor: runs the declarative [`Effect`]s that `update`
//! returns and reports every outcome back as an [`Action`].
//!
//! Interface:
//!  - [`Services`] is the bundle of services and paths the effects call.
//!    [`Services::new`] builds the production set; tests build one on
//!    mock base URLs and a temporary directory.
//!  - [`EffectRunner::new`] takes the services and the action sender the
//!    event loop reads from. Background-task progress
//!    ([`TaskEvent`](crate::tasks::TaskEvent)) is forwarded onto the same
//!    sender as `Action::Task`.
//!  - [`EffectRunner::run`] starts the effects. Most effects spawn a task
//!    and return at once; their results (success, failure, cancellation)
//!    arrive later as actions.
//!
//! Invariants:
//!   * No blocking I/O inside `.await` bodies here.
//!   * `action_tx.send(..)` in background arms uses `let _ =` -- receiver
//!     being dropped is a valid shutdown signal.
//!   * The `Effect` match is EXHAUSTIVE -- no dead branches, no
//!     SpawnVersionInstall arm.

use std::sync::Arc;

use tokio::sync::mpsc;

use super::app::{Action, AppState, Effect, JavaPickerRow};
use crate::auth::service::{AccountAuthEvent, AccountService};
use crate::install::install_version;
use crate::java::service::JavaService;
use crate::launcher;
use crate::loader::service::LoaderService;
use crate::loader::types::{LoaderInfo, LoaderType};
use crate::modpack::service::ModpackService;
use crate::mods::curseforge::service::CurseForgeService;
use crate::mods::service::ModrinthService;
use crate::mojang::client::MojangClient;
use crate::mojang::types::VersionEntry;
use crate::packs::service::PackService;
use crate::persistence::paths::AppPaths;
use crate::services::{
    clone_instance, create_instance, delete_instance, list_instances, rename_instance, set_group,
};
use crate::tasks::{TaskEvent, TaskManager, DEFAULT_MAX_CONCURRENT};
use crate::tui::jobs::JobKey;

/// The services and paths the effects call.
pub struct Services {
    pub paths: AppPaths,
    pub mojang: Arc<MojangClient>,
    pub account_service: Arc<AccountService>,
    pub java_service: Arc<JavaService>,
    pub loader_service: Arc<LoaderService>,
    pub modrinth_service: Arc<ModrinthService>,
    pub cf_service: Arc<CurseForgeService>,
    pub modpack_service: Arc<ModpackService>,
    pub pack_service: Arc<PackService>,
}

impl Services {
    /// The production services, talking to the real Mojang, Microsoft,
    /// Modrinth, CurseForge and loader endpoints. Building them does no I/O.
    pub fn new(paths: AppPaths) -> anyhow::Result<Self> {
        let mojang = Arc::new(MojangClient::new()?);
        let http_for_auth = reqwest::Client::builder()
            .user_agent(crate::mojang::client::USER_AGENT)
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| anyhow::anyhow!("reqwest for auth: {e}"))?;
        let account_service = Arc::new(AccountService::new(&paths, http_for_auth));
        // JavaService owns the Mojang JRE + Adoptium clients.
        let java_service =
            Arc::new(JavaService::new().map_err(|e| anyhow::anyhow!("JavaService::new: {e}"))?);
        let loader_service =
            Arc::new(LoaderService::new().map_err(|e| anyhow::anyhow!("LoaderService::new: {e}"))?);
        let modrinth_service = Arc::new(
            ModrinthService::new().map_err(|e| anyhow::anyhow!("ModrinthService::new: {e}"))?,
        );
        // Pitfall 1: `CurseForgeService::new` returns `Ok` even when no API
        // key is configured (the F keybind then no-ops via
        // `api_key_present()`); the `?` guards against unexpected ctor
        // failures such as a malformed key tripping header parsing.
        let cf_service = Arc::new(
            CurseForgeService::new().map_err(|e| anyhow::anyhow!("CurseForgeService::new: {e}"))?,
        );
        let modpack_service = Arc::new(
            ModpackService::new().map_err(|e| anyhow::anyhow!("ModpackService::new: {e}"))?,
        );
        let pack_service =
            Arc::new(PackService::new().map_err(|e| anyhow::anyhow!("PackService::new: {e}"))?);
        Ok(Self {
            paths,
            mojang,
            account_service,
            java_service,
            loader_service,
            modrinth_service,
            cf_service,
            modpack_service,
            pack_service,
        })
    }
}

/// Runs effects against a [`Services`] bundle and reports outcomes as
/// actions on the sender it was built with.
pub struct EffectRunner {
    services: Services,
    task_manager: TaskManager,
    action_tx: mpsc::Sender<Action>,
}

impl EffectRunner {
    /// Build a runner. Must be called inside a Tokio runtime: it spawns the
    /// task that forwards background-task progress onto `action_tx`.
    pub fn new(services: Services, action_tx: mpsc::Sender<Action>) -> Self {
        let (task_tx, mut task_rx) = mpsc::channel::<TaskEvent>(256);
        let task_manager = TaskManager::new(task_tx, DEFAULT_MAX_CONCURRENT);
        let forward_tx = action_tx.clone();
        tokio::spawn(async move {
            while let Some(evt) = task_rx.recv().await {
                if forward_tx.send(Action::Task(evt)).await.is_err() {
                    break;
                }
            }
        });
        Self {
            services,
            task_manager,
            action_tx,
        }
    }

    pub fn services(&self) -> &Services {
        &self.services
    }

    /// Start `effects` in order. `state` is the just-updated state, read
    /// for the few effects that need it (launch display names, stopping a
    /// running game).
    pub async fn run(&self, effects: Vec<Effect>, state: &AppState) {
        let Services {
            paths,
            mojang,
            account_service,
            java_service,
            loader_service,
            modrinth_service,
            cf_service,
            modpack_service,
            pack_service,
        } = &self.services;
        let task_manager = &self.task_manager;
        let action_tx = &self.action_tx;
        for eff in effects {
            match eff {
                Effect::Quit => {
                    // No additional work -- should_quit flag drives loop exit.
                }

                Effect::FetchInstances => {
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match list_instances(&paths).await {
                            Ok(list) => {
                                let _ = tx.send(Action::InstancesLoaded(list)).await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::FetchManifest => {
                    let paths = paths.clone();
                    let mojang = Arc::clone(mojang);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        let cache = paths.cache_dir.join("manifest_v2.json");
                        match mojang.fetch_manifest(&cache).await {
                            Ok(m) => {
                                let _ = tx.send(Action::ManifestLoaded(m.versions)).await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::CreateInstance {
                    display_name,
                    mc_version_id,
                    version_url,
                    version_sha1,
                } => {
                    // Step 1: create the instance record (fast, no network).
                    // Done synchronously in an async block so the compiler doesn't
                    // need 'static on task_manager.
                    let paths2 = paths.clone();
                    let mojang2 = Arc::clone(mojang);
                    let tx = action_tx.clone();
                    match create_instance(paths, &display_name, &mc_version_id).await {
                        Err(e) => {
                            let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                        }
                        Ok(manifest) => {
                            // Refresh instance list immediately.
                            if let Ok(list) = list_instances(paths).await {
                                let _ = tx.send(Action::InstancesLoaded(list)).await;
                            }
                            let slug = manifest.slug.clone();
                            let entry = VersionEntry {
                                id: mc_version_id.clone(),
                                version_type: "release".into(),
                                url: version_url,
                                time: String::new(),
                                release_time: String::new(),
                                sha1: version_sha1,
                                compliance_level: 1,
                            };
                            // Step 2: hand off the install work to TaskManager so
                            // the TUI stays responsive during the download.
                            let job_id = task_manager.next_job_id();
                            let tx2 = tx.clone();
                            task_manager.spawn_task(job_id, move |task_tx, token| async move {
                                let res = install_version(
                                    job_id, &paths2, &mojang2, task_tx, token, &slug, &entry,
                                )
                                .await;
                                let action = match &res {
                                    Ok(()) => Action::VersionInstalled { slug: slug.clone() },
                                    Err(e) => Action::VersionInstallFailed {
                                        slug: slug.clone(),
                                        error: e.to_string(),
                                    },
                                };
                                let _ = tx2.send(action).await;
                                res.map_err(|e| anyhow::anyhow!("{e}"))
                            });
                        }
                    }
                }

                Effect::DeleteInstance(slug) => {
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match delete_instance(&paths, &slug).await {
                            Ok(()) => {
                                let _ = tx.send(Action::InstanceDeleted(slug)).await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::RenameInstance { slug, new_name } => {
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match rename_instance(&paths, &slug, &new_name).await {
                            Ok(m) => {
                                let _ = tx
                                    .send(Action::InstanceRenamed {
                                        slug,
                                        new_name: m.display_name,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::CloneInstance {
                    source_slug,
                    new_name,
                } => {
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match clone_instance(&paths, &source_slug, &new_name).await {
                            Ok(m) => {
                                let _ = tx
                                    .send(Action::InstanceCloned {
                                        source_slug,
                                        new_slug: m.slug,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::SetGroup { slug, group } => {
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match set_group(&paths, &slug, group).await {
                            Ok(_m) => match list_instances(&paths).await {
                                Ok(list) => {
                                    let _ = tx.send(Action::InstancesLoaded(list)).await;
                                }
                                Err(e) => {
                                    let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                                }
                            },
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::LaunchInstance { slug, auth_ctx } => {
                    let paths2 = paths.clone();
                    let svc = Arc::clone(account_service);
                    let java_svc = Arc::clone(java_service);
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();
                    let slug_for_task = slug.clone();
                    task_manager.spawn_task(job_id, move |task_tx, token| async move {
                        let slug = slug_for_task;
                        // Store the token in state via LaunchJobStarted BEFORE blocking on launch.
                        let _ = tx
                            .send(Action::LaunchJobStarted {
                                slug: slug.clone(),
                                token: token.clone(),
                            })
                            .await;
                        let _ = tx
                            .send(Action::InstanceLaunched { slug: slug.clone() })
                            .await;
                        let res = launcher::service::launch_instance(
                            &paths2,
                            &slug,
                            auth_ctx,
                            Some(svc.as_ref()),
                            java_svc.as_ref(),
                            task_tx,
                            token,
                            job_id,
                        )
                        .await;
                        match res {
                            Ok(duration_ms) => {
                                let _ = tx.send(Action::InstanceExited { slug, duration_ms }).await;
                            }
                            Err(crate::error::AppError::Cancelled) => {
                                let _ = tx
                                    .send(Action::InstanceExited {
                                        slug,
                                        duration_ms: 0,
                                    })
                                    .await;
                            }
                            Err(crate::error::AppError::LaunchFailed { code, message }) => {
                                let _ = tx
                                    .send(Action::LaunchFailed {
                                        slug,
                                        error: format!("exit code {code}"),
                                        log_tail: message,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::LaunchFailed {
                                        slug,
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                        Ok(())
                    });
                }

                Effect::KillProcess { slug } => {
                    state.jobs.request_cancel(&JobKey::Launch(slug.clone()));
                }

                Effect::StartDeviceCodeAuth => {
                    let svc = Arc::clone(account_service);
                    let tx = action_tx.clone();
                    let token = tokio_util::sync::CancellationToken::new();
                    let _ = action_tx
                        .send(Action::AddAccountTokenCreated(token.clone()))
                        .await;
                    let (event_tx, mut event_rx) = mpsc::channel::<AccountAuthEvent>(16);
                    // Forwarder: AccountAuthEvent -> Action
                    let tx_fwd = tx.clone();
                    tokio::spawn(async move {
                        while let Some(ev) = event_rx.recv().await {
                            let action = match ev {
                                AccountAuthEvent::Started {
                                    user_code,
                                    verification_uri,
                                    expires_in,
                                } => Action::AccountAuthStarted {
                                    user_code,
                                    verification_uri,
                                    expires_at: std::time::Instant::now()
                                        + std::time::Duration::from_secs(expires_in),
                                },
                                AccountAuthEvent::Progress { stage } => {
                                    Action::AccountAuthProgress { stage }
                                }
                            };
                            if tx_fwd.send(action).await.is_err() {
                                break;
                            }
                        }
                    });
                    tokio::spawn(async move {
                        match svc.start_device_code_auth(token, event_tx).await {
                            Ok(out) => {
                                let _ = tx
                                    .send(Action::AccountAdded {
                                        account: out.account,
                                    })
                                    .await;
                            }
                            Err(crate::auth::AuthError::UserCancelled) => {
                                // Cancellation is expected -- silently return to AccountsList.
                                let _ = tx.send(Action::CloseAccounts).await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::AccountAuthFailed {
                                        reason: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::RemoveAccount { id } => {
                    let svc = Arc::clone(account_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = svc.remove_account(&id).await {
                            let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                        }
                        if let Ok(list) = svc.list_accounts().await {
                            let _ = tx.send(Action::AccountsLoaded(list)).await;
                        }
                    });
                }

                Effect::ActivateAccount { id } => {
                    let svc = Arc::clone(account_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = svc.activate_account(&id).await {
                            let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                        }
                        if let Ok(list) = svc.list_accounts().await {
                            let _ = tx.send(Action::AccountsLoaded(list)).await;
                        }
                    });
                }

                Effect::FetchAccounts => {
                    let svc = Arc::clone(account_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.list_accounts().await {
                            Ok(list) => {
                                let _ = tx.send(Action::AccountsLoaded(list)).await;
                            }
                            Err(e) => {
                                let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                            }
                        }
                    });
                }

                Effect::FetchSystemJavas { slug } => {
                    let svc = Arc::clone(java_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        let system_javas = svc.list_system_javas().await;
                        let mut options = vec![JavaPickerRow::Auto];
                        for sj in system_javas {
                            options.push(JavaPickerRow::Detected(sj));
                        }
                        options.push(JavaPickerRow::Manual);
                        let _ = tx
                            .send(Action::JavaPickerOptionsLoaded { slug, options })
                            .await;
                    });
                }

                Effect::SetJavaOverride { slug, override_id } => {
                    let svc = Arc::clone(java_service);
                    let paths = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc
                            .set_override_for_instance(&paths, &slug, override_id)
                            .await
                        {
                            Ok(()) => {
                                let _ = tx.send(Action::JavaOverrideSet { slug }).await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::JavaOverrideFailed {
                                        slug,
                                        reason: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::FetchLoaderVersions { slug, loader_type } => {
                    let svc = Arc::clone(loader_service);
                    let mc_version = state
                        .instances
                        .iter()
                        .find(|m| m.slug == slug)
                        .map(|m| m.mc_version_id.clone())
                        .unwrap_or_default();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.list_loader_versions(loader_type, &mc_version).await {
                            Ok(versions) => {
                                let _ = tx
                                    .send(Action::LoaderVersionsLoaded {
                                        slug,
                                        loader: loader_type,
                                        versions,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::LoaderInstallFailed {
                                        slug,
                                        loader: loader_type,
                                        version: String::new(),
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::InstallLoader {
                    slug,
                    loader_type,
                    mc_version,
                    loader_version,
                } => {
                    let svc = Arc::clone(loader_service);
                    let java = Arc::clone(java_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();
                    let slug_for_task = slug.clone();
                    let loader_version_for_task = loader_version.clone();

                    // Forwarder: install_loader emits TaskEvent::Progress through `lt_tx`.
                    // Phase 7 (D-02): filter [log-tail]-prefixed messages into
                    // Action::LoaderInstallLogTail (updates log_tail without clobbering gauge);
                    // non-prefixed messages flow into Action::LoaderInstallProgress as before.
                    let (lt_tx, mut lt_rx) = mpsc::channel::<TaskEvent>(64);
                    {
                        let tx_fwd = tx.clone();
                        let slug_fwd = slug.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = lt_rx.recv().await {
                                if let TaskEvent::Progress { pct, msg, .. } = evt {
                                    if let Some(tail) = msg.strip_prefix("[log-tail] ") {
                                        let _ = tx_fwd
                                            .send(Action::LoaderInstallLogTail {
                                                slug: slug_fwd.clone(),
                                                tail: tail.to_string(),
                                            })
                                            .await;
                                    } else {
                                        let _ = tx_fwd
                                            .send(Action::LoaderInstallProgress {
                                                slug: slug_fwd.clone(),
                                                pct,
                                                step_label: msg,
                                                bytes_done: 0,
                                                bytes_total: 0,
                                            })
                                            .await;
                                    }
                                }
                            }
                        });
                    }

                    task_manager.spawn_task(job_id, move |_task_tx, token| async move {
                        let slug = slug_for_task;
                        let _ = tx
                            .send(Action::LoaderInstallStarted {
                                slug: slug.clone(),
                                token: token.clone(),
                            })
                            .await;

                        // Phase 7 (D-06): resolve the JRE for the installer subprocess BEFORE
                        // calling install_loader. The vanilla version JSON must already be on
                        // disk (Phase 2/3 install_version) -- if not, surface a typed error.
                        let jre_path = match java
                            .resolve_jre_for_mc_version_install(&paths2, &mc_version)
                            .await
                        {
                            Ok(p) => p,
                            Err(e) => {
                                let _ = tx
                                    .send(Action::LoaderInstallFailed {
                                        slug,
                                        loader: loader_type,
                                        version: loader_version_for_task,
                                        error: format!("JRE resolution failed: {e}"),
                                        log_tail: String::new(),
                                    })
                                    .await;
                                return Ok(());
                            }
                        };

                        let res = svc
                            .install_loader(
                                &paths2,
                                &slug,
                                &mc_version,
                                loader_type,
                                &loader_version_for_task,
                                &jre_path,
                                lt_tx,
                                token,
                                job_id,
                            )
                            .await;

                        match res {
                            Ok(()) => {
                                let _ = tx.send(Action::LoaderInstalled { slug }).await;
                            }
                            Err(crate::loader::error::LoaderError::Cancelled) => {
                                // Treat cancellation as a clean completion for UI purposes:
                                // the CancelLoaderInstall handler in update() already moved
                                // the active view back to InstanceList.
                                let _ = tx.send(Action::LoaderInstalled { slug }).await;
                            }
                            Err(e) => {
                                // Phase 7 (LOAD-06): extract subprocess stderr from
                                // LoaderError::SubprocessExit to surface in the failure modal.
                                let log_tail = match &e {
                                    crate::loader::error::LoaderError::SubprocessExit {
                                        tail,
                                        ..
                                    } => tail.clone(),
                                    _ => String::new(),
                                };
                                let _ = tx
                                    .send(Action::LoaderInstallFailed {
                                        slug,
                                        loader: loader_type,
                                        version: loader_version_for_task,
                                        error: e.to_string(),
                                        log_tail,
                                    })
                                    .await;
                            }
                        }
                        Ok(())
                    });
                }

                Effect::CancelLoaderInstall { slug: _ } => {
                    // The token.cancel() already happened in update() -- this arm is a
                    // no-op hook for symmetry with KillProcess. The install task
                    // observes the cancellation token and returns LoaderError::Cancelled.
                }

                Effect::RemoveLoader { slug } => {
                    let svc = Arc::clone(loader_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.remove_loader(&paths2, &slug).await {
                            Ok(()) => {
                                let _ = tx.send(Action::LoaderInstalled { slug }).await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::LoaderInstallFailed {
                                        slug,
                                        loader: LoaderType::Fabric, // placeholder -- remove failure modal copy doesn't depend on type
                                        version: String::new(),
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                // Phase 8 (08-08): Modrinth integration effect arms -- wired below.
                // Install progress (`Effect::InstallModWithDeps`) flows through the
                // existing `download_pane` via `Action::Task(TaskEvent::Progress)`,
                // NOT a blocking install modal -- UI-SPEC §11 invariant.
                Effect::SearchModrinth {
                    slug,
                    query,
                    mc,
                    loader,
                } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc
                            .search(
                                &query,
                                mc.as_deref(),
                                loader.as_ref(),
                                Some(&paths2),
                                Some(&slug),
                            )
                            .await
                        {
                            Ok(hits) => {
                                let _ =
                                    tx.send(Action::ModBrowserSearchLoaded { slug, hits }).await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, slug = %slug, "Modrinth search failed");
                                let _ = tx
                                    .send(Action::ModBrowserSearchFailed {
                                        slug,
                                        message: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::FetchModDetail { slug, project_id } => {
                    let svc = Arc::clone(modrinth_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.get_project(&project_id).await {
                            Ok(detail) => {
                                let _ = tx.send(Action::ModDetailLoaded { slug, detail }).await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    slug = %slug,
                                    project_id = %project_id,
                                    "Modrinth get_project failed",
                                );
                            }
                        }
                    });
                }

                Effect::ListModVersions {
                    slug,
                    project_id,
                    project_title: _,
                    mc,
                    loader,
                } => {
                    let svc = Arc::clone(modrinth_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc
                            .list_versions(&project_id, mc.as_deref(), loader.as_ref())
                            .await
                        {
                            Ok(versions) => {
                                let _ = tx.send(Action::ModVersionsLoaded { slug, versions }).await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    slug = %slug,
                                    project_id = %project_id,
                                    "Modrinth list_versions failed",
                                );
                                // Surface as empty list -- the version-picker empty-state
                                // copy ("No versions match...") will render.
                                let _ = tx
                                    .send(Action::ModVersionsLoaded {
                                        slug,
                                        versions: Vec::new(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::ResolveModDependencies {
                    slug,
                    project_id,
                    project_title,
                    version_id,
                    version_label,
                    mc,
                    loader,
                } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc
                            .resolve_dependencies(&paths2, &slug, &version_id, &mc, loader.as_ref())
                            .await
                        {
                            Ok(graph) => {
                                let _ = tx
                                    .send(Action::ModDepsResolved {
                                        slug,
                                        project_id,
                                        project_title,
                                        version_id,
                                        version_label,
                                        graph: Box::new(graph),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                // Surface dep-resolution failures via the install-failed
                                // modal -- same UX surface as a download error.
                                let _ = tx
                                    .send(Action::ModInstallFailed {
                                        slug,
                                        mod_title: project_title,
                                        version_label,
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::InstallModWithDeps {
                    slug,
                    project_slug,
                    project_title,
                    root_version,
                    graph,
                } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();

                    // Forwarder: ModrinthService emits TaskEvent::Progress through `lt_tx`.
                    // Translate each event into Action::Task so it flows through the
                    // existing `state.active_jobs` → `download_pane` LineGauge -- NOT
                    // a blocking install modal (UI-SPEC §11).
                    let (lt_tx, mut lt_rx) = mpsc::channel::<TaskEvent>(64);
                    {
                        let tx_fwd = tx.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = lt_rx.recv().await {
                                // Only Progress events drive the download_pane LineGauge.
                                // Completed/Failed are signalled separately via the per-arm
                                // ModInstalled / ModInstallFailed actions below.
                                if let TaskEvent::Progress { id, pct, msg } = evt {
                                    let _ = tx_fwd
                                        .send(Action::Task(TaskEvent::Progress { id, pct, msg }))
                                        .await;
                                }
                            }
                        });
                    }

                    let slug_for_task = slug.clone();
                    let project_slug_for_task = project_slug.clone();
                    let project_title_for_task = project_title.clone();
                    let root_version_for_task = root_version.clone();
                    let graph_for_task = graph.clone();
                    task_manager.spawn_task(job_id, move |_task_tx, token| async move {
                        let slug = slug_for_task;
                        let _ = tx
                            .send(Action::ModInstallStarted {
                                slug: slug.clone(),
                                project_id: root_version_for_task.project_id.clone(),
                                token: token.clone(),
                            })
                            .await;

                        let res = svc
                            .install_mod_into_instance(
                                &paths2,
                                &slug,
                                &project_slug_for_task,
                                &project_title_for_task,
                                &root_version_for_task,
                                &graph_for_task,
                                lt_tx,
                                token,
                                job_id,
                            )
                            .await;

                        match res {
                            Ok(()) => {
                                let _ = tx
                                    .send(Action::ModInstalled {
                                        slug,
                                        project_id: root_version_for_task.project_id.clone(),
                                    })
                                    .await;
                            }
                            Err(crate::mods::error::ModrinthError::Cancelled) => {
                                // Treat cancellation as a clean completion (Phase 6 precedent --
                                // run.rs lines 962-967 for LoaderInstall). The user already
                                // returned to ModBrowser via the cancel path.
                                let _ = tx
                                    .send(Action::ModInstalled {
                                        slug,
                                        project_id: root_version_for_task.project_id.clone(),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::ModInstallFailed {
                                        slug,
                                        mod_title: project_title_for_task,
                                        version_label: root_version_for_task.version_number.clone(),
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                        Ok(())
                    });
                }

                Effect::ToggleModEnabledEff {
                    slug,
                    mod_id,
                    want_enabled,
                } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        let res = if want_enabled {
                            svc.enable_mod(&paths2, &slug, &mod_id).await
                        } else {
                            svc.disable_mod(&paths2, &slug, &mod_id).await
                        };
                        match res {
                            Ok(()) => {
                                let _ = tx
                                    .send(Action::ModToggled {
                                        slug,
                                        mod_id,
                                        enabled: want_enabled,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    slug = %slug,
                                    mod_id = %mod_id,
                                    "Modrinth toggle_mod_enabled failed",
                                );
                            }
                        }
                    });
                }

                Effect::UninstallMod { slug, mod_id } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.uninstall_mod(&paths2, &slug, &mod_id).await {
                            Ok(()) => {
                                let _ = tx.send(Action::ModUninstalled { slug, mod_id }).await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    slug = %slug,
                                    mod_id = %mod_id,
                                    "Modrinth uninstall_mod failed",
                                );
                            }
                        }
                    });
                }

                Effect::FetchInstalledMods { slug } => {
                    let svc = Arc::clone(modrinth_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.list_installed_mods(&paths2, &slug).await {
                            Ok(mods) => {
                                let _ = tx.send(Action::InstalledModsLoaded { slug, mods }).await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    slug = %slug,
                                    "Modrinth list_installed_mods failed",
                                );
                                let _ = tx
                                    .send(Action::InstalledModsLoaded {
                                        slug,
                                        mods: Vec::new(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                // Phase 9 (09-07): CurseForge effect arms -- LOCKED design with 4
                // SEPARATE arms (SearchCurseForge / FetchCfMod / ListCfFiles /
                // InstallCfMod). Mirrors Phase 8's separate-fetch-then-list pattern
                // (FetchModDetail + ListModVersions). Do NOT collapse into a
                // combined `OpenCfFilePicker` effect -- the design relies on the
                // Action ping-pong: CfBrowser(Activate) → FetchCfMod →
                // CfBrowserDetailLoaded → ListCfFiles → CfFilePickerLoaded.
                //
                // Install progress (`Effect::InstallCfMod`) flows through the
                // existing `download_pane` via `Action::Task(TaskEvent::Progress)`,
                // NOT a blocking install modal -- UI-SPEC §11 invariant inherited
                // from Phase 8.
                Effect::SearchCurseForge {
                    slug,
                    query,
                    mc,
                    loader,
                } => {
                    let svc = Arc::clone(cf_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let loader_info = synthetic_loader_info_from_cf_type(loader);
                    tokio::spawn(async move {
                        match svc
                            .search(
                                &query,
                                mc.as_deref(),
                                loader_info.as_ref(),
                                Some(&paths2),
                                Some(&slug),
                            )
                            .await
                        {
                            Ok(hits) => {
                                let _ = tx.send(Action::CfBrowserSearchLoaded { slug, hits }).await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, slug = %slug, "CurseForge search failed");
                                let _ = tx
                                    .send(Action::CfBrowserSearchFailed {
                                        slug,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::FetchCfMod { slug, mod_id } => {
                    let svc = Arc::clone(cf_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.get_mod(mod_id).await {
                            Ok(detail) => {
                                let _ = tx
                                    .send(Action::CfBrowserDetailLoaded { slug, detail })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e, slug = %slug, mod_id, "CurseForge get_mod failed"
                                );
                                let _ = tx
                                    .send(Action::CfBrowserSearchFailed {
                                        slug,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::ListCfFiles {
                    slug,
                    mod_id,
                    mc,
                    loader,
                } => {
                    // Mirrors Phase 8 ListModVersions: the spawned task fetches BOTH
                    // the project detail (needed for CfFilePickerLoaded.mod_detail)
                    // AND the file list. One extra get_mod round-trip per file-picker
                    // open (~50ms) -- acceptable for v1; deferred caching to v2.
                    let svc = Arc::clone(cf_service);
                    let tx = action_tx.clone();
                    let loader_info = synthetic_loader_info_from_cf_type(loader);
                    tokio::spawn(async move {
                        let res: Result<_, crate::mods::curseforge::error::CurseForgeError> =
                            async {
                                let detail = svc.get_mod(mod_id).await?;
                                let files = svc
                                    .list_files(mod_id, mc.as_deref(), loader_info.as_ref())
                                    .await?;
                                Ok::<_, crate::mods::curseforge::error::CurseForgeError>((
                                    detail, files,
                                ))
                            }
                            .await;
                        match res {
                            Ok((detail, files)) => {
                                let _ = tx
                                    .send(Action::CfFilePickerLoaded {
                                        slug,
                                        mod_detail: detail,
                                        files,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e, slug = %slug, mod_id, "CurseForge list_files failed"
                                );
                                let _ = tx
                                    .send(Action::CfBrowserSearchFailed {
                                        slug,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::InstallCfMod {
                    slug,
                    mod_detail,
                    file,
                } => {
                    // Verbatim per 09-RESEARCH.md §"Effect arm template" lines
                    // 1163-1216. Mirrors Phase 8 InstallModWithDeps mpsc-forwarder
                    // pattern, plus the FileNotDownloadable → CfModInstallFailed
                    // mapping that carries `web_url: Some(...)` so the modal can
                    // render the actionable browser link (MOD-04 load-bearing path).
                    let svc = Arc::clone(cf_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();

                    // Forwarder: cf_service emits TaskEvent::Progress through
                    // `lt_tx`. Translate each event into Action::Task so it flows
                    // through the existing `state.active_jobs` → `download_pane`
                    // LineGauge -- NOT a blocking install modal (UI-SPEC §11).
                    let (lt_tx, mut lt_rx) = mpsc::channel::<TaskEvent>(64);
                    {
                        let tx_fwd = tx.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = lt_rx.recv().await {
                                if let TaskEvent::Progress { id, pct, msg } = evt {
                                    let _ = tx_fwd
                                        .send(Action::Task(TaskEvent::Progress { id, pct, msg }))
                                        .await;
                                }
                            }
                        });
                    }

                    let slug_for_task = slug.clone();
                    let mod_id = mod_detail.id;
                    let file_id = file.id;
                    task_manager.spawn_task(job_id, move |_task_tx, token| async move {
                        let slug = slug_for_task;
                        let _ = tx
                            .send(Action::CfModInstallStarted {
                                slug: slug.clone(),
                                mod_id,
                                file_id,
                                token: token.clone(),
                            })
                            .await;

                        let res = svc
                            .install_mod_into_instance(
                                &paths2,
                                &slug,
                                mod_detail.as_ref(),
                                file.as_ref(),
                                lt_tx,
                                token,
                                job_id,
                            )
                            .await;

                        match res {
                        Ok(()) => {
                            let _ = tx.send(Action::CfModInstalled { slug, mod_id }).await;
                        }
                        Err(crate::mods::curseforge::error::CurseForgeError::Cancelled) => {
                            // Silent -- the cancel path already pruned
                            // `JobKey::Mod` jobs (if applicable). Phase 6/8 precedent.
                            let _ = tx.send(Action::CfModInstalled { slug, mod_id }).await;
                        }
                        Err(
                            crate::mods::curseforge::error::CurseForgeError::FileNotDownloadable {
                                web_url,
                                ..
                            },
                        ) => {
                            let _ = tx
                                .send(Action::CfModInstallFailed {
                                    slug,
                                    mod_title: mod_detail.name.clone(),
                                    file_label: file.display_name.clone(),
                                    error: "Author has disabled third-party downloads".into(),
                                    web_url: Some(web_url),
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(Action::CfModInstallFailed {
                                    slug,
                                    mod_title: mod_detail.name.clone(),
                                    file_label: file.display_name.clone(),
                                    error: e.to_string(),
                                    web_url: None,
                                })
                                .await;
                        }
                    }
                        Ok(())
                    });
                }

                // ── Phase 10 (10-06): Modpack import effect arms ──
                Effect::ImportModpack { mrpack_path } => {
                    let svc = Arc::clone(modpack_service);
                    let mojang_arc = Arc::clone(mojang);
                    let loader_svc = Arc::clone(loader_service);
                    let java_svc = Arc::clone(java_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();

                    // Derive a human-readable modpack name from the file stem for use
                    // in ModpackImportStarted (before the slug is assigned by create_instance).
                    let modpack_name_for_started = mrpack_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("modpack")
                        .to_string();

                    // mpsc forwarder: ModpackService emits TaskEvent::Progress through lt_tx.
                    // Translate each event into Action::ModpackImportProgress for gauge updates.
                    let (lt_tx, mut lt_rx) = mpsc::channel::<TaskEvent>(64);
                    {
                        let tx_fwd = tx.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = lt_rx.recv().await {
                                if let TaskEvent::Progress { pct, msg, .. } = evt {
                                    // Slug is not known at the forwarder layer (it is assigned
                                    // inside import_mrpack after create_instance). Use an empty
                                    // slug; the ModpackImportProgress update arm matches on the
                                    // active_view shape rather than on the slug.
                                    let _ = tx_fwd
                                        .send(Action::ModpackImportProgress {
                                            slug: String::new(),
                                            pct,
                                            step_label: msg,
                                            bytes_done: 0,
                                            bytes_total: 0,
                                        })
                                        .await;
                                }
                            }
                        });
                    }

                    let mrpack_path_for_task = mrpack_path.clone();
                    let modpack_name_for_task = modpack_name_for_started.clone();

                    task_manager.spawn_task(job_id, move |_task_tx, token| async move {
                        // Dispatch ModpackImportStarted BEFORE calling import_mrpack so the
                        // progress modal opens immediately. The slug is a placeholder (empty)
                        // because the real slug is not known until import_mrpack returns.
                        let _ = tx
                            .send(Action::ModpackImportStarted {
                                slug: String::new(),
                                modpack_name: modpack_name_for_task.clone(),
                                token: token.clone(),
                            })
                            .await;

                        let res = svc
                            .import_mrpack(
                                &paths2,
                                &mrpack_path_for_task,
                                &mojang_arc,
                                &loader_svc,
                                &java_svc,
                                lt_tx,
                                token,
                                job_id,
                            )
                            .await;

                        match res {
                            Ok(manifest) => {
                                let _ = tx
                                    .send(Action::ModpackImported {
                                        slug: manifest.slug,
                                    })
                                    .await;
                            }
                            Err(crate::modpack::error::ModpackError::Cancelled) => {
                                // HIGH-2 regression fix: dispatch ModpackImportCancelled
                                // (NOT ModpackImported{slug:""}, which would call remove("")
                                // -- a no-op against the real-slug HashMap key, leaving a
                                // stale CancellationToken in `JobKey::Modpack` jobs).
                                // The dedicated ModpackImportCancelled arm calls clear()
                                // regardless of which slug was assigned before cancel.
                                let _ = tx.send(Action::ModpackImportCancelled).await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::ModpackImportFailed {
                                        modpack_name: modpack_name_for_task,
                                        error: e.to_string(),
                                        log_tail: String::new(),
                                    })
                                    .await;
                            }
                        }
                        Ok(())
                    });
                }

                Effect::CancelModpackImport => {
                    // The token.cancel() already happened in update() -- this arm is a
                    // no-op hook for symmetry with CancelLoaderInstall. The import task
                    // observes the cancellation token and returns ModpackError::Cancelled;
                    // service-side cleanup (remove_dir_all) ran in import_mrpack's outer arm.
                }

                // ── Phase 11 (11-04): Pack browser + install effect arms ─────────
                Effect::SearchPacks {
                    slug,
                    kind,
                    query,
                    mc,
                } => {
                    let svc = Arc::clone(pack_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc
                            .search(&query, kind, mc.as_deref(), Some(&paths2), Some(&slug))
                            .await
                        {
                            Ok(hits) => {
                                let _ = tx
                                    .send(Action::PackBrowserSearchLoaded { slug, kind, hits })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, %slug, ?kind, "PackService search failed");
                                let _ = tx
                                    .send(Action::PackBrowserSearchFailed {
                                        slug,
                                        kind,
                                        message: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::FetchInstalledPacks { slug, kind } => {
                    let svc = Arc::clone(pack_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.list_installed(&paths2, &slug, kind).await {
                            Ok(packs) => {
                                let _ = tx
                                    .send(Action::InstalledPacksLoaded { slug, kind, packs })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, %slug, ?kind, "list_installed failed")
                            }
                        }
                    });
                }

                Effect::DropInstallPack {
                    slug,
                    kind,
                    path,
                    token,
                } => {
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        let project = path.display().to_string();
                        match crate::packs::install::drop_pack_from_path(
                            &paths2, &slug, kind, &path, &token,
                        )
                        .await
                        {
                            Ok(_outcome) => {
                                let _ = tx
                                    .send(Action::PackInstalled {
                                        slug,
                                        kind,
                                        project,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::PackDropFailed {
                                        slug,
                                        kind,
                                        project,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::InstallPackFromModrinth {
                    slug,
                    kind,
                    project_id,
                    project_slug,
                    project_title,
                    version,
                } => {
                    let svc = Arc::clone(pack_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let job_id = task_manager.next_job_id();

                    // Progress forwarder (mirrors InstallModWithDeps pattern).
                    let (lt_tx, mut lt_rx) = mpsc::channel::<crate::tasks::TaskEvent>(64);
                    {
                        let tx_fwd = tx.clone();
                        tokio::spawn(async move {
                            while let Some(evt) = lt_rx.recv().await {
                                if let crate::tasks::TaskEvent::Progress { id, pct, msg } = evt {
                                    let _ = tx_fwd
                                        .send(Action::Task(crate::tasks::TaskEvent::Progress {
                                            id,
                                            pct,
                                            msg,
                                        }))
                                        .await;
                                }
                            }
                        });
                    }

                    let slug_task = slug.clone();
                    let project_id_task = project_id.clone();
                    let project_title_task = project_title.clone();
                    let version_label_task = version.version_number.clone();
                    task_manager.spawn_task(job_id, move |_task_tx, token| async move {
                    let slug = slug_task;
                    let _ = tx
                        .send(Action::PackInstallStarted {
                            slug: slug.clone(),
                            kind,
                            project: project_id_task.clone(),
                            token: token.clone(),
                        })
                        .await;
                    match svc
                        .install_modrinth(
                            &paths2,
                            &slug,
                            kind,
                            &version,
                            &project_slug,
                            &project_id,
                            &project_title,
                            lt_tx,
                            token,
                            job_id,
                        )
                        .await
                    {
                        Ok(_row) => {
                            let _ = tx
                                .send(Action::PackInstalled {
                                    slug,
                                    kind,
                                    project: project_id_task,
                                })
                                .await;
                        }
                        Err(crate::packs::error::PackError::Cancelled) => {
                            tracing::info!(%slug, ?kind, %project_id_task, "pack install cancelled");
                            let _ = tx
                                .send(Action::PackInstallCancelled {
                                    slug,
                                    kind,
                                    project: project_id_task,
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(Action::PackInstallFailed {
                                    slug,
                                    kind,
                                    project: project_id_task,
                                    pack_title: project_title_task,
                                    version_label: version_label_task,
                                    error: e.to_string(),
                                })
                                .await;
                        }
                    }
                    Ok(())
                });
                }

                Effect::FetchPackVersions {
                    slug,
                    kind,
                    project_id,
                    project_slug,
                    project_title,
                    mc,
                } => {
                    // GAP-11-A: browser Enter-key auto-pick install chain.
                    // 1. list_versions for the picked project (kind-aware, MC-filtered).
                    // 2. pick first `is_latest_stable=true`; fallback `versions.first()`.
                    // 3. get_version to materialise the full ModrinthVersion body.
                    // 4. dispatch Action::AutoStartPackInstall, which fans out to
                    //    Effect::InstallPackFromModrinth (handler above).
                    let svc = Arc::clone(pack_service);
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.list_versions(&project_id, mc.as_deref(), kind).await {
                            Ok(entries) => {
                                let entry_opt = entries
                                    .iter()
                                    .find(|v| v.is_latest_stable)
                                    .cloned()
                                    .or_else(|| entries.first().cloned());
                                let Some(entry) = entry_opt else {
                                    let _ = tx
                                        .send(Action::PackVersionsFailed {
                                            slug,
                                            kind,
                                            project_id,
                                            message: "no compatible versions found".to_string(),
                                        })
                                        .await;
                                    return;
                                };
                                match svc.get_version(&entry.version_id).await {
                                    Ok(version) => {
                                        let _ = tx
                                            .send(Action::AutoStartPackInstall {
                                                slug,
                                                kind,
                                                project_id,
                                                project_slug,
                                                project_title,
                                                version,
                                            })
                                            .await;
                                    }
                                    Err(e) => {
                                        let _ = tx
                                            .send(Action::PackVersionsFailed {
                                                slug,
                                                kind,
                                                project_id,
                                                message: e.to_string(),
                                            })
                                            .await;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(Action::PackVersionsFailed {
                                        slug,
                                        kind,
                                        project_id,
                                        message: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::TogglePackEnabledEff { slug, kind, mod_id } => {
                    let svc = Arc::clone(pack_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.toggle_pack_enabled(&paths2, &slug, &mod_id, kind).await {
                            Ok(new_enabled) => {
                                let _ = tx
                                    .send(Action::PackToggled {
                                        slug,
                                        kind,
                                        mod_id,
                                        new_enabled,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, %slug, ?kind, "toggle_pack_enabled failed");
                                let _ = tx
                                    .send(Action::PackToggleFailed {
                                        slug,
                                        kind,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    });
                }

                Effect::UninstallPack { slug, kind, mod_id } => {
                    let svc = Arc::clone(pack_service);
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        match svc.uninstall_pack(&paths2, &slug, &mod_id, kind).await {
                            Ok(()) => {
                                let _ = tx
                                    .send(Action::PackUninstalled { slug, kind, mod_id })
                                    .await;
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, %slug, ?kind, "uninstall_pack failed")
                            }
                        }
                    });
                }

                Effect::FetchIcon {
                    source,
                    project_id,
                    url,
                    purpose,
                } => {
                    // No-op when icons are disabled or the service didn't build.
                    let Some(svc) = state.icon_service.as_ref().map(Arc::clone) else {
                        continue;
                    };
                    let paths2 = paths.clone();
                    let tx = action_tx.clone();
                    let target = purpose.target_rect();
                    tokio::spawn(async move {
                        match svc
                            .fetch_and_decode(&paths2, source, &project_id, &url, target)
                            .await
                        {
                            Ok(()) => {
                                let _ = tx.send(Action::IconFetched { source, project_id }).await;
                            }
                            Err(e) => {
                                // Per Phase 13 D-05/D-06: blank icon area + warn.
                                // No user-facing toast, no retry.
                                tracing::warn!(
                                    error = %e,
                                    ?source,
                                    %project_id,
                                    ?purpose,
                                    "icon fetch failed -- detail pane keeps blank icon area"
                                );
                            }
                        }
                    });
                }

                // Phase 14: stub. Wired with real registry calls in 14-05/14-06.
                // For now, log + emit an empty `InstalledIconsResolved` so the
                // action machinery is exercised end-to-end and downstream tests
                // can verify the dispatch path without the actual API call.
                Effect::ResolveInstalledIcons { slug, source } => {
                    let tx = action_tx.clone();
                    tokio::spawn(async move {
                        tracing::debug!(
                            %slug,
                            ?source,
                            "ResolveInstalledIcons stub -- real hydration lands in 14-05/14-06"
                        );
                        let _ = tx
                            .send(Action::InstalledIconsResolved {
                                slug,
                                source,
                                hits: Vec::new(),
                            })
                            .await;
                    });
                }
            }
        }
    }
}

/// Map a CurseForge `modLoaderType` integer back to a synthetic `LoaderInfo`
/// suitable for `cf_service.search` / `cf_service.list_files`. Only the `kind`
/// field is read by the underlying filter (`curseforge_loader_type`), so the
/// `version` / `version_id` strings can be empty.
///
/// Phase 9 (09-07): the `Effect::SearchCurseForge` / `Effect::ListCfFiles`
/// variants carry `Option<i32>` (already filtered through update arm), but the
/// service signatures take `Option<&LoaderInfo>`. The 1:1 inverse is exact
/// because `curseforge_loader_type` is total over the four valid loader kinds.
fn synthetic_loader_info_from_cf_type(cf_type: Option<i32>) -> Option<LoaderInfo> {
    use crate::domain::instance::ModloaderKind;
    let kind = match cf_type? {
        1 => ModloaderKind::Forge,
        4 => ModloaderKind::Fabric,
        5 => ModloaderKind::Quilt,
        6 => ModloaderKind::NeoForge,
        _ => return None,
    };
    Some(LoaderInfo {
        kind,
        version: String::new(),
        version_id: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use httpmock::prelude::*;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::mods::curseforge::client::CurseForgeClient;
    use crate::mods::modrinth::client::ModrinthClient;

    /// A runner whose Modrinth / CurseForge services point at `server` and
    /// whose paths live in `td`. Nothing else is called by these tests.
    fn runner(server: &MockServer, td: &TempDir) -> (EffectRunner, mpsc::Receiver<Action>) {
        let paths = AppPaths::with_roots(
            td.path().join("data"),
            td.path().join("config"),
            td.path().join("cache"),
        );
        let modrinth = || ModrinthClient::new_with_base_url(server.base_url()).unwrap();
        let services = Services {
            mojang: Arc::new(MojangClient::new().unwrap()),
            account_service: Arc::new(AccountService::new(&paths, reqwest::Client::new())),
            java_service: Arc::new(JavaService::new().unwrap()),
            loader_service: Arc::new(LoaderService::new().unwrap()),
            modrinth_service: Arc::new(ModrinthService::with_client(modrinth())),
            cf_service: Arc::new(CurseForgeService::with_client(
                CurseForgeClient::new_with_base_url("test-key", server.base_url()).unwrap(),
            )),
            modpack_service: Arc::new(ModpackService::new().unwrap()),
            pack_service: Arc::new(PackService::with_client(modrinth())),
            paths,
        };
        let (tx, rx) = mpsc::channel(16);
        (EffectRunner::new(services, tx), rx)
    }

    async fn next_action(rx: &mut mpsc::Receiver<Action>) -> Action {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("no action within 10 s")
            .expect("action channel closed")
    }

    #[tokio::test]
    async fn fetch_instances_reports_the_list() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let (runner, mut rx) = runner(&server, &td);
        crate::services::create_instance(&runner.services().paths, "Main", "1.21.4")
            .await
            .unwrap();
        runner
            .run(vec![Effect::FetchInstances], &AppState::default())
            .await;
        match next_action(&mut rx).await {
            Action::InstancesLoaded(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].display_name, "Main");
            }
            other => panic!("expected InstancesLoaded, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delete_of_a_missing_instance_reports_a_service_error() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let (runner, mut rx) = runner(&server, &td);
        runner
            .run(
                vec![Effect::DeleteInstance("ghost".into())],
                &AppState::default(),
            )
            .await;
        assert!(matches!(
            next_action(&mut rx).await,
            Action::ServiceErrored(_)
        ));
    }

    #[tokio::test]
    async fn modrinth_search_reports_hits() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let search = server.mock(|when, then| {
            when.method(GET)
                .path("/v2/search")
                .query_param("query", "sodium");
            then.status(200).body(
                json!({"hits": [{"project_id": "AANobbMI", "slug": "sodium",
                    "title": "Sodium", "description": "x", "downloads": 1}]})
                .to_string(),
            );
        });
        let (runner, mut rx) = runner(&server, &td);
        let effect = Effect::SearchModrinth {
            slug: "main".into(),
            query: "sodium".into(),
            mc: Some("1.21.4".into()),
            loader: None,
        };
        runner.run(vec![effect], &AppState::default()).await;
        match next_action(&mut rx).await {
            Action::ModBrowserSearchLoaded { slug, hits } => {
                assert_eq!(slug, "main");
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].project_id, "AANobbMI");
            }
            other => panic!("expected ModBrowserSearchLoaded, got {other:?}"),
        }
        search.assert();
    }

    #[tokio::test]
    async fn modrinth_search_error_reports_failure() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        server.mock(|when, then| {
            when.method(GET).path("/v2/search");
            then.status(500);
        });
        let (runner, mut rx) = runner(&server, &td);
        let effect = Effect::SearchModrinth {
            slug: "main".into(),
            query: "x".into(),
            mc: None,
            loader: None,
        };
        runner.run(vec![effect], &AppState::default()).await;
        assert!(matches!(
            next_action(&mut rx).await,
            Action::ModBrowserSearchFailed { slug, .. } if slug == "main"
        ));
    }

    /// The loader filter reaches CurseForge as `modLoaderType`; with no
    /// filter the parameter is left out.
    #[tokio::test]
    async fn curseforge_search_sends_the_loader_filter() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let fabric = server.mock(|when, then| {
            when.method(GET)
                .path("/v1/mods/search")
                .query_param("modLoaderType", "4");
            then.status(200).body(json!({"data": []}).to_string());
        });
        let any = server.mock(|when, then| {
            when.method(GET)
                .path("/v1/mods/search")
                .query_param_missing("modLoaderType");
            then.status(200).body(json!({"data": []}).to_string());
        });
        let (runner, mut rx) = runner(&server, &td);
        for loader in [Some(4), None] {
            let effect = Effect::SearchCurseForge {
                slug: "main".into(),
                query: "sodium".into(),
                mc: None,
                loader,
            };
            runner.run(vec![effect], &AppState::default()).await;
            assert!(matches!(
                next_action(&mut rx).await,
                Action::CfBrowserSearchLoaded { hits, .. } if hits.is_empty()
            ));
        }
        fabric.assert();
        any.assert();
    }

    #[tokio::test]
    async fn curseforge_search_error_reports_failure() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        server.mock(|when, then| {
            when.method(GET).path("/v1/mods/search");
            then.status(503);
        });
        let (runner, mut rx) = runner(&server, &td);
        let effect = Effect::SearchCurseForge {
            slug: "main".into(),
            query: "x".into(),
            mc: None,
            loader: None,
        };
        runner.run(vec![effect], &AppState::default()).await;
        assert!(matches!(
            next_action(&mut rx).await,
            Action::CfBrowserSearchFailed { slug, .. } if slug == "main"
        ));
    }

    /// An unreadable mod ledger still answers, with an empty list, so the
    /// installed-mods view leaves its loading state.
    #[tokio::test]
    async fn installed_mods_error_reports_an_empty_list() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let (runner, mut rx) = runner(&server, &td);
        let ledger = runner.services().paths.instance_mod_ledger("main");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        std::fs::write(&ledger, "not json").unwrap();
        runner
            .run(
                vec![Effect::FetchInstalledMods {
                    slug: "main".into(),
                }],
                &AppState::default(),
            )
            .await;
        match next_action(&mut rx).await {
            Action::InstalledModsLoaded { slug, mods } => {
                assert_eq!(slug, "main");
                assert!(mods.is_empty());
            }
            other => panic!("expected InstalledModsLoaded, got {other:?}"),
        }
    }

    /// Stopping a game cancels its launch token but leaves the job tracked
    /// until the game reports its exit.
    #[tokio::test]
    async fn kill_process_cancels_the_launch_token() {
        let (server, td) = (MockServer::start(), TempDir::new().unwrap());
        let (runner, _rx) = runner(&server, &td);
        let mut state = AppState::default();
        let token = CancellationToken::new();
        state
            .jobs
            .start(JobKey::Launch("main".into()), token.clone());
        runner
            .run(
                vec![Effect::KillProcess {
                    slug: "main".into(),
                }],
                &state,
            )
            .await;
        assert!(token.is_cancelled());
        assert!(state.jobs.is_running(&JobKey::Launch("main".into())));
    }
}
