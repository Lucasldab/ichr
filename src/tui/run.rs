//! Async event loop. Reads crossterm events, background actions and a
//! render tick, dispatches them through `update`, hands the returned
//! `Effect`s to the [`EffectRunner`](super::effects::EffectRunner), and
//! redraws. Also maps terminal events to actions per view.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use ratatui::crossterm::event::{Event as CtEvent, EventStream, KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::mpsc;
use tokio::time::interval;

use super::app::{update, Action, ActiveView, AppState, CreateStep, VersionFilter};
use super::effects::{EffectRunner, Services};
use super::terminal::Tui;
use super::view::view;
use crate::config::ActionKey;
use crate::mojang::types::VersionEntry;
use crate::packs::kind::PackKind;
use crate::persistence::paths::AppPaths;
use crate::services::list_instances;
use crate::tui::jobs::JobKey;

/// Apply the version filter + case-insensitive substring search. Always
/// excludes `old_beta` and `old_alpha` -- those are out of Phase 2 scope per
/// ROADMAP "Out of Scope".
pub fn filter_version_list<'a>(
    versions: &'a [VersionEntry],
    filter: VersionFilter,
    search: &str,
) -> Vec<&'a VersionEntry> {
    let search_lc = search.to_ascii_lowercase();
    versions
        .iter()
        .filter(|v| match v.version_type.as_str() {
            "release" => true,
            "snapshot" => filter == VersionFilter::All,
            _ => false,
        })
        .filter(|v| {
            if search_lc.is_empty() {
                true
            } else {
                v.id.to_ascii_lowercase().contains(&search_lc)
            }
        })
        .collect()
}

/// Run the TUI event loop until `Action::Quit` is dispatched.
///
/// Consumes the terminal; callers must call `tui::restore_terminal` after
/// this returns (whether Ok or Err).
///
/// `image_picker` is the Phase 13 image-protocol picker built in
/// `tui::init_terminal`. `None` means the terminal didn't respond to the
/// protocol query (or returned `Halfblocks`, which Spike 001 verified is
/// unusable at row sizes); callers downstream check `state.icon_rendering_enabled`
/// before carving icon Rects in the detail pane.
pub async fn run(
    mut terminal: Tui,
    image_picker: Option<ratatui_image::picker::Picker>,
) -> anyhow::Result<()> {
    // Resolve platform paths.
    let paths =
        AppPaths::resolve().ok_or_else(|| anyhow::anyhow!("cannot resolve platform paths"))?;

    let (action_tx, mut action_rx) = mpsc::channel::<Action>(256);
    let effects = EffectRunner::new(Services::new(paths.clone())?, action_tx.clone());

    // Phase 9 (09-07): seed AppState with the CurseForge api-key flag so the
    // F keybind can no-op silently and instance_list can render the title hint.
    // Use struct-update syntax to satisfy clippy::field_reassign_with_default
    // (Phase 1 precedent -- same pattern as arch/os).
    //
    // User config: load `<config_dir>/config.toml` once at startup. Missing
    // file or parse errors fall back to defaults (see `config::Config::load`).
    let config = std::sync::Arc::new(crate::config::Config::load(
        &paths.config_dir.join("config.toml"),
    ));
    // Phase 13: derive the icon-rendering toggle from the detected
    // protocol. Predicate lives in `icons::rendering_enabled` so the
    // halfblocks-rejection rule stays unit-testable (Spike 001 verdict).
    let icon_rendering_enabled = crate::icons::rendering_enabled(image_picker.as_ref());

    // Build the icon service iff icons are enabled. The service owns its
    // own picker clone (Picker is `Clone`) so AppState's copy can be used
    // directly for any future picker introspection without locking the
    // service.
    let icon_service = if icon_rendering_enabled {
        match image_picker.clone() {
            Some(picker) => match crate::icons::IconService::new(picker) {
                Ok(svc) => Some(std::sync::Arc::new(svc)),
                Err(e) => {
                    tracing::warn!(error = %e, "icon service failed to build -- icons disabled");
                    None
                }
            },
            None => None,
        }
    } else {
        None
    };

    let mut state = AppState {
        cf_api_key_present: effects.services().cf_service.api_key_present(),
        config,
        image_picker,
        icon_rendering_enabled,
        icon_service,
        ..AppState::default()
    };

    // Load instances on startup.
    {
        let paths2 = paths.clone();
        let tx = action_tx.clone();
        tokio::spawn(async move {
            match list_instances(&paths2).await {
                Ok(list) => {
                    let _ = tx.send(Action::InstancesLoaded(list)).await;
                }
                Err(e) => {
                    let _ = tx.send(Action::ServiceErrored(e.to_string())).await;
                }
            }
        });
    }

    // Load accounts on startup.
    {
        let svc = Arc::clone(&effects.services().account_service);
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

    let mut events = EventStream::new();
    let mut render_tick = interval(Duration::from_millis(16));
    // Interval fires immediately on the first poll; consume that initial tick
    // so the first real render happens after the loop starts.
    render_tick.tick().await;

    // Initial render before entering the select loop.
    terminal.draw(|f| view(&state, f))?;

    loop {
        tokio::select! {
            biased;

            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(ev)) => {
                        if let Some(action) = map_event(ev, &state) {
                            let pending = update(&mut state, action);
                            effects.run(pending, &state).await;
                        }
                    }
                    Some(Err(e)) => {
                        tracing::warn!(error = %e, "crossterm event stream error");
                    }
                    None => break,
                }
            }

            maybe_action = action_rx.recv() => {
                match maybe_action {
                    Some(action) => {
                        let pending = update(&mut state, action);
                        effects.run(pending, &state).await;
                    }
                    None => break,
                }
            }

            _ = render_tick.tick() => {
                terminal.draw(|f| view(&state, f))?;
            }
        }

        if state.should_quit {
            break;
        }
    }

    Ok(())
}

/// Translate a crossterm event into an `Action` based on the current view context.
///
/// `map_event_pub` is the public alias used by integration tests.
pub fn map_event_pub(ev: CtEvent, state: &AppState) -> Option<Action> {
    map_event(ev, state)
}

fn map_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    // Global: Ctrl+C always quits.
    if let CtEvent::Key(KeyEvent {
        code: KeyCode::Char('c'),
        modifiers,
        ..
    }) = &ev
    {
        if modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Action::Quit);
        }
    }

    match &state.active_view {
        ActiveView::InstanceList { .. } => map_instance_list_event(ev, state),
        ActiveView::CreateModal(CreateStep::NameInput { .. }) => map_name_input_event(ev, state),
        ActiveView::CreateModal(CreateStep::VersionPicker { .. }) => {
            map_version_picker_event(ev, state)
        }
        ActiveView::DeleteConfirm { .. } => map_delete_confirm_event(ev),
        ActiveView::RenameInline { .. } => map_rename_inline_event(ev, state),
        ActiveView::GroupInline { .. } => map_group_inline_event(ev, state),
        ActiveView::LaunchFailedModal { .. } => map_launch_failed_modal_event(ev),
        ActiveView::AccountsList { .. } => map_accounts_list_event(ev, state),
        ActiveView::AddAccountDeviceCode { .. } => map_add_account_device_code_event(ev),
        ActiveView::AccountAuthFailed { .. } => map_account_auth_failed_event(ev),
        ActiveView::JavaPickerModal { .. } => {
            super::views::java_picker_modal::map_java_picker_event(ev)
        }
        // Phase 6: loader modals -- event mappers wired in 06-08.
        ActiveView::LoaderPickerModal { .. } => {
            super::views::loader_picker_modal::map_loader_picker_event(ev)
        }
        ActiveView::LoaderVersionPickerModal { .. } => {
            super::views::loader_version_picker_modal::map_loader_version_picker_event(ev)
        }
        ActiveView::LoaderInstallProgressModal { .. } => {
            super::views::loader_install_progress_modal::map_loader_install_progress_event(
                ev, state,
            )
        }
        ActiveView::LoaderInstallFailedModal { .. } => {
            super::views::loader_install_failed_modal::map_loader_install_failed_event(ev)
        }
        ActiveView::LoaderSwitchConfirm { .. } => {
            super::views::loader_switch_confirm::map_loader_switch_confirm_event(ev)
        }
        // Phase 8 (08-08): Modrinth view event mappers.
        ActiveView::ModBrowser(_) => super::views::mod_browser::map_mod_browser_event(ev, state),
        ActiveView::ModVersionPickerModal { .. } => {
            super::views::mod_version_picker_modal::map_mod_version_picker_event(ev)
        }
        ActiveView::DepConfirmModal { .. } => {
            super::views::dep_confirm_modal::map_dep_confirm_event(ev, state)
        }
        ActiveView::InstalledModsList { .. } => {
            super::views::installed_mods_list::map_installed_mods_list_event(ev)
        }
        ActiveView::UninstallModConfirm { .. } => {
            super::views::uninstall_mod_confirm::map_uninstall_mod_confirm_event(ev)
        }
        ActiveView::ModInstallFailedModal { .. } => {
            super::views::mod_install_failed_modal::map_mod_install_failed_event(ev)
        }
        // Phase 9 (09-07): CurseForge view event mappers.
        ActiveView::CfBrowser(_) => super::views::cf_browser::map_cf_browser_event(ev, state),
        // Phase 10 (10-06): Modpack import view event mappers.
        ActiveView::ModpackImportPathInput { .. } => {
            super::views::modpack_import_path_modal::map_modpack_import_path_event(ev)
        }
        ActiveView::ModpackImportProgressModal { .. } => {
            super::views::modpack_import_progress_modal::map_modpack_import_progress_event(ev)
        }
        ActiveView::ModpackImportFailedModal { .. } => {
            super::views::modpack_import_failed_modal::map_modpack_import_failed_event(ev)
        }
        ActiveView::CfFilePickerModal { .. } => {
            super::views::cf_file_picker_modal::map_cf_file_picker_event(ev)
        }
        ActiveView::CfInstallFailedModal { .. } => {
            super::views::cf_install_failed_modal::map_cf_install_failed_event(ev)
        }
        // Phase 11 (11-04): pack browser + installed packs list + drop-path + confirm.
        ActiveView::PackBrowser { .. } => {
            super::views::pack_browser::map_pack_browser_event(ev, state)
        }
        ActiveView::InstalledPacksList { .. } => {
            super::views::installed_packs_list::map_installed_packs_list_event(ev, state)
        }
        ActiveView::PackDropPathInput { .. } => {
            super::views::pack_drop_path_modal::map_pack_drop_path_event(ev)
        }
        ActiveView::UninstallPackConfirm { .. } => {
            super::views::uninstall_pack_confirm::map_uninstall_pack_confirm_event(ev)
        }
        ActiveView::PackInstallFailedModal { .. } => {
            super::views::pack_install_failed_modal::map_pack_install_failed_event(ev)
        }
    }
}

fn map_instance_list_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    // Configurable-keybind dispatch (`~/.config/ichr/config.toml ->
    // [keybinds]`). Runs before the hardcoded match arms so user
    // overrides win. Actions whose slot is not yet rebindable
    // (s/r/x/d/Esc/arrow-nav/k) keep their hardcoded handlers below.
    if let CtEvent::Key(kev) = ev {
        let kb = &state.config.keybinds;
        if kb.matches(ActionKey::Quit, &kev) {
            return Some(Action::Quit);
        }
        if kb.matches(ActionKey::OpenCreateInstance, &kev) {
            return Some(Action::OpenCreateModal);
        }
        if kb.matches(ActionKey::OpenModpackImport, &kev) {
            return Some(Action::OpenModpackImport);
        }
        if kb.matches(ActionKey::OpenAccountsList, &kev) {
            return Some(Action::OpenAccounts);
        }
        // Per-instance actions: need a selected, non-running target.
        if let ActiveView::InstanceList { selected } = &state.active_view {
            if let Some(m) = state.instances.get(*selected) {
                let slug = m.slug.clone();
                let running = state.jobs.is_running(&JobKey::Launch(slug.clone()));
                if kb.matches(ActionKey::LaunchInstance, &kev) {
                    return if running {
                        // T-03-05-01 belt-and-suspenders: ignore launch
                        // attempts on a running instance.
                        None
                    } else {
                        Some(Action::LaunchInstance { slug })
                    };
                }
                if kb.matches(ActionKey::OpenJavaPicker, &kev) {
                    // Cannot change Java mid-run.
                    return if running {
                        None
                    } else {
                        Some(Action::OpenJavaPicker { slug })
                    };
                }
                if kb.matches(ActionKey::OpenLoaderPicker, &kev) {
                    let installing = state.jobs.is_running(&JobKey::Loader(slug.clone()));
                    return if running || installing {
                        None
                    } else {
                        Some(Action::OpenLoaderPicker { slug })
                    };
                }
                if kb.matches(ActionKey::OpenModBrowser, &kev) {
                    // Pitfall 8 (08-RESEARCH.md): silent no-op while a mod
                    // install is in flight.
                    return if state.jobs.is_running(&JobKey::Mod(slug.clone())) {
                        None
                    } else {
                        Some(Action::OpenModBrowser { slug })
                    };
                }
                if kb.matches(ActionKey::OpenInstalledMods, &kev) {
                    return Some(Action::OpenInstalledMods { slug });
                }
                if kb.matches(ActionKey::OpenCfBrowser, &kev) {
                    // Pitfall 1 + 8 inheritance.
                    return if state.cf_api_key_present
                        && !state.jobs.is_running(&JobKey::Mod(slug.clone()))
                    {
                        Some(Action::OpenCfBrowser { slug })
                    } else {
                        None
                    };
                }
                if kb.matches(ActionKey::OpenPackResourceBrowser, &kev) {
                    let in_flight = state
                        .jobs
                        .is_running(&JobKey::Pack(slug.clone(), PackKind::Resource));
                    return if in_flight {
                        None
                    } else {
                        Some(Action::OpenPackBrowser {
                            slug,
                            kind: PackKind::Resource,
                        })
                    };
                }
                if kb.matches(ActionKey::OpenPackShaderBrowser, &kev) {
                    let in_flight = state
                        .jobs
                        .is_running(&JobKey::Pack(slug.clone(), PackKind::Shader));
                    return if in_flight {
                        None
                    } else {
                        Some(Action::OpenPackBrowser {
                            slug,
                            kind: PackKind::Shader,
                        })
                    };
                }
            }
        }
    }
    // Hardcoded fallback for keys that don't (yet) have a configurable
    // slot: Esc-as-quit, lifecycle keys (s/r/x/d), and arrow / hjk-style
    // navigation. Migrating these to `[keybinds]` is a follow-up.
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::Quit),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('s'),
            ..
        }) => {
            if let ActiveView::InstanceList { selected } = &state.active_view {
                if let Some(m) = state.instances.get(*selected) {
                    if state.jobs.is_running(&JobKey::Launch(m.slug.clone())) {
                        return Some(Action::StopInstance {
                            slug: m.slug.clone(),
                        });
                    }
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('r'),
            ..
        }) => {
            if let ActiveView::InstanceList { selected } = &state.active_view {
                if let Some(m) = state.instances.get(*selected) {
                    return Some(Action::OpenRenameInline {
                        slug: m.slug.clone(),
                        current: m.display_name.clone(),
                    });
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('x'),
            ..
        }) => Some(Action::CloneSelected),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('d'),
            ..
        }) => {
            if let ActiveView::InstanceList { selected } = &state.active_view {
                if let Some(m) = state.instances.get(*selected) {
                    // T-03-05-02: block deletion of a running instance.
                    if state.jobs.is_running(&JobKey::Launch(m.slug.clone())) {
                        return None;
                    }
                    return Some(Action::OpenDeleteConfirm {
                        slug: m.slug.clone(),
                        display_name: m.display_name.clone(),
                    });
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('g'),
            ..
        }) => {
            if let ActiveView::InstanceList { selected } = &state.active_view {
                if let Some(m) = state.instances.get(*selected) {
                    return Some(Action::OpenGroupInput {
                        slug: m.slug.clone(),
                        current: m.group.clone().unwrap_or_default(),
                    });
                }
            }
            None
        }
        // ── Configurable bindings (A / j / L / M / m / F / R / S) live in
        //   `[keybinds]` and are dispatched at the top of this fn. The
        //   arms that previously matched these letters were removed when
        //   the dispatcher landed -- editing config.toml is the way to
        //   change them now. The hardcoded arms below cover keys that do
        //   not yet have a slot in the keybind enum (Down/Up/k for nav,
        //   c/i are bound but their lowercase forms still flow through
        //   the same code).
        CtEvent::Key(KeyEvent {
            code: KeyCode::Down,
            ..
        }) => Some(Action::MoveSelection(1)),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Up, ..
        }) => Some(Action::MoveSelection(-1)),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('k'),
            ..
        }) => Some(Action::MoveSelection(-1)),
        _ => None,
    }
}

fn map_accounts_list_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseAccounts),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('a'),
            ..
        }) => Some(Action::AddAccount),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('x'),
            ..
        }) => {
            if let ActiveView::AccountsList { selected } = &state.active_view {
                if let Some(account) = state.accounts.get(*selected) {
                    return Some(Action::RemoveAccount {
                        id: account.id.clone(),
                    });
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) => {
            if let ActiveView::AccountsList { selected } = &state.active_view {
                if let Some(account) = state.accounts.get(*selected) {
                    return Some(Action::ActivateAccount {
                        id: account.id.clone(),
                    });
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Down,
            ..
        })
        | CtEvent::Key(KeyEvent {
            code: KeyCode::Char('j'),
            ..
        }) => Some(Action::MoveSelection(1)),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Up, ..
        })
        | CtEvent::Key(KeyEvent {
            code: KeyCode::Char('k'),
            ..
        }) => Some(Action::MoveSelection(-1)),
        _ => None,
    }
}

fn map_add_account_device_code_event(ev: CtEvent) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CancelAddAccount),
        _ => None,
    }
}

fn map_account_auth_failed_event(ev: CtEvent) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseModal),
        _ => None,
    }
}

fn map_launch_failed_modal_event(ev: CtEvent) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseModal),
        _ => None,
    }
}

fn map_name_input_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseModal),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Backspace,
            ..
        }) => Some(Action::BackspaceName),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) => {
            if let ActiveView::CreateModal(CreateStep::NameInput { current, .. }) =
                &state.active_view
            {
                return Some(Action::SubmitInstanceName(current.clone()));
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            ..
        }) if !modifiers.contains(KeyModifiers::CONTROL) => Some(Action::TypeName(c)),
        // Bracketed-paste payload (08.1-04 / GAP-8-C): the terminal delivers
        // pasted text as a single `Event::Paste(String)` when bracketed paste
        // is enabled at terminal init. Route the whole payload through one
        // action dispatch instead of a stream of synthetic key events.
        CtEvent::Paste(s) => Some(Action::PasteName(s)),
        _ => None,
    }
}

fn map_version_picker_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseModal),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('t'),
            ..
        }) => {
            let new_filter = match state.versions_filter {
                VersionFilter::Releases => VersionFilter::All,
                VersionFilter::All => VersionFilter::Releases,
            };
            Some(Action::SetVersionFilter(new_filter))
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Backspace,
            ..
        }) => Some(Action::BackspaceSearch),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) => {
            // Select the first visible version.
            if let ActiveView::CreateModal(CreateStep::VersionPicker { filter, search, .. }) =
                &state.active_view
            {
                let visible = filter_version_list(&state.versions, *filter, search);
                if let Some(v) = visible.first() {
                    return Some(Action::SelectVersion(v.id.clone()));
                }
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            ..
        }) if !modifiers.contains(KeyModifiers::CONTROL) => Some(Action::TypeSearch(c)),
        _ => None,
    }
}

fn map_delete_confirm_event(ev: CtEvent) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char('y'),
            ..
        })
        | CtEvent::Key(KeyEvent {
            code: KeyCode::Char('Y'),
            ..
        }) => Some(Action::ConfirmDelete),
        CtEvent::Key(_) => Some(Action::CancelDelete),
        _ => None,
    }
}

fn map_rename_inline_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CloseModal),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Backspace,
            ..
        }) => Some(Action::BackspaceRename),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) => {
            if let ActiveView::RenameInline { current, .. } = &state.active_view {
                return Some(Action::SubmitRename(current.clone()));
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            ..
        }) if !modifiers.contains(KeyModifiers::CONTROL) => Some(Action::TypeRename(c)),
        _ => None,
    }
}

fn map_group_inline_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    match ev {
        CtEvent::Key(KeyEvent {
            code: KeyCode::Esc, ..
        }) => Some(Action::CancelGroupInput),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Backspace,
            ..
        }) => Some(Action::BackspaceGroup),
        CtEvent::Key(KeyEvent {
            code: KeyCode::Enter,
            ..
        }) => {
            if matches!(state.active_view, ActiveView::GroupInline { .. }) {
                return Some(Action::SubmitGroup);
            }
            None
        }
        CtEvent::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers,
            ..
        }) if !modifiers.contains(KeyModifiers::CONTROL) => Some(Action::TypeGroup(c)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_input_state(current: &str) -> AppState {
        AppState {
            active_view: ActiveView::CreateModal(CreateStep::NameInput {
                current: current.to_string(),
                error: None,
            }),
            ..AppState::default()
        }
    }

    /// GAP-8-C / 08.1-04: bracketed-paste payload from the terminal must map
    /// to a single `PasteName` action carrying the whole pasted string.
    /// Mirrors the mod_browser / cf_browser paste-event tests for consistency.
    #[test]
    fn paste_event_emits_paste_name_action() {
        let state = name_input_state("");
        let pasted = "MyInstance".to_string();
        let result = map_name_input_event(CtEvent::Paste(pasted.clone()), &state);
        match result {
            Some(Action::PasteName(got)) => assert_eq!(got, pasted),
            other => panic!("expected PasteName, got {other:?}"),
        }
    }
}
