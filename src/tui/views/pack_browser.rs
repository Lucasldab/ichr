//! Pack browser -- Modrinth resource / shader pack adapter for the shared
//! search browser (`crate::tui::browser`), parameterised by `PackKind`.
//!
//! No loader or MC filter chips (packs are not loader-specific). `D`
//! (uppercase, browse mode) opens the drop-from-path modal.

use ratatui::crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::Frame;

use crate::packs::kind::PackKind;
use crate::tui::app::{Action, ActiveView, AppState};
use crate::tui::browser::{self, BrowserLook, DetailView};

pub fn render_pack_browser(f: &mut Frame, area: Rect, state: &AppState) {
    let ActiveView::PackBrowser { kind, browser: b } = &state.active_view else {
        return;
    };
    let kind_label = match kind {
        PackKind::Resource => "Resource Packs",
        PackKind::Shader => "Shader Packs",
    };
    let look = BrowserLook {
        title: format!("{kind_label} -- {}", b.slug),
        source: "Modrinth",
        search_target: format!("Modrinth {kind_label}"),
        noun: "pack",
        filter_chips: false,
        footer_keys: "D drop-from-path",
        icon_rows: true,
    };
    let detail = DetailView {
        byline: None,
        body: None,
    };
    browser::render(f, area, state, b, &look, detail);
}

/// Map crossterm events to Actions for the PackBrowser view: `D` in
/// browse mode opens the drop-from-path modal, everything else follows
/// [`browser::map_event`].
pub fn map_pack_browser_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    let ActiveView::PackBrowser { kind, browser: b } = &state.active_view else {
        return None;
    };
    if let CtEvent::Key(KeyEvent {
        code: KeyCode::Char('D'),
        modifiers,
        ..
    }) = ev
    {
        if !b.is_searching && !modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Action::PackDropPathOpen {
                slug: b.slug.clone(),
                kind: *kind,
            });
        }
    }
    browser::map_event(ev, b.is_searching, false, &state.config.keybinds).map(Action::PackBrowser)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::browser::{BrowserInput, SearchBrowser};

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn key_shift(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::SHIFT))
    }

    fn browser_state(kind: PackKind, is_searching: bool) -> AppState {
        AppState {
            active_view: ActiveView::PackBrowser {
                kind,
                browser: SearchBrowser {
                    is_searching,
                    ..SearchBrowser::new("foo")
                },
            },
            ..AppState::default()
        }
    }

    #[test]
    fn filter_keys_are_not_commands() {
        let s = browser_state(PackKind::Resource, false);
        assert!(map_pack_browser_event(key(KeyCode::Char('v')), &s).is_none());
        assert!(map_pack_browser_event(key(KeyCode::Char('l')), &s).is_none());
    }

    #[test]
    fn esc_closes_browser() {
        let s = browser_state(PackKind::Resource, false);
        assert!(matches!(
            map_pack_browser_event(key(KeyCode::Esc), &s),
            Some(Action::PackBrowser(BrowserInput::Close))
        ));
    }

    #[test]
    fn uppercase_d_opens_drop_modal_with_kind() {
        for kind in [PackKind::Resource, PackKind::Shader] {
            let s = browser_state(kind, false);
            let result = map_pack_browser_event(key_shift(KeyCode::Char('D')), &s);
            assert!(
                matches!(
                    &result,
                    Some(Action::PackDropPathOpen { kind: k, slug }) if *k == kind && slug == "foo"
                ),
                "expected PackDropPathOpen({kind:?}); got {result:?}"
            );
        }
    }

    #[test]
    fn uppercase_d_types_in_search_mode() {
        let s = browser_state(PackKind::Resource, true);
        assert!(matches!(
            map_pack_browser_event(key_shift(KeyCode::Char('D')), &s),
            Some(Action::PackBrowser(BrowserInput::Type('D')))
        ));
    }
}
