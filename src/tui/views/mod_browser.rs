//! Mod browser -- Modrinth mods adapter for the shared search browser
//! (`crate::tui::browser`).
//!
//! The adapter supplies the wording, the MC / loader chips and the detail
//! pane body (author, latest version, license, categories). Modes, keys,
//! selection, scroll and layout live in the shared module.

use ratatui::crossterm::event::Event as CtEvent;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::Frame;

use crate::tui::app::{Action, ActiveView, AppState};
use crate::tui::browser::{self, thousands, BrowserLook, DetailView, FILTER_FOOTER_KEYS};

pub fn render_mod_browser(f: &mut Frame, area: Rect, state: &AppState) {
    let ActiveView::ModBrowser(b) = &state.active_view else {
        return;
    };
    let look = BrowserLook {
        title: format!("Mods -- {}", b.slug),
        source: "Modrinth",
        search_target: "Modrinth".to_string(),
        noun: "mod",
        filter_chips: true,
        footer_keys: FILTER_FOOTER_KEYS,
        icon_rows: true,
    };
    let detail = DetailView {
        byline: b.detail.as_ref().map(|d| d.author.clone()),
        body: b.detail.as_ref().map(|d| {
            vec![
                Line::raw(d.body.clone()),
                Line::raw(""),
                Line::raw(format!("Downloads: {}", thousands(d.downloads))),
                Line::raw(format!(
                    "Latest: {} ({})",
                    d.latest_version_label, d.latest_version_channel
                )),
                Line::raw(format!("License: {}", d.license_id)),
                Line::raw(format!("Categories: {}", d.categories.join(", "))),
            ]
        }),
    };
    browser::render(f, area, state, b, &look, detail);
}

/// Translate a crossterm event to an Action for the ModBrowser view. See
/// [`browser::map_event`] for the key map.
pub fn map_mod_browser_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    let ActiveView::ModBrowser(b) = &state.active_view else {
        return None;
    };
    browser::map_event(ev, b.is_searching, true).map(Action::ModBrowser)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::browser::{BrowserInput, SearchBrowser};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn state(is_searching: bool) -> AppState {
        AppState {
            active_view: ActiveView::ModBrowser(SearchBrowser {
                is_searching,
                ..SearchBrowser::new("foo")
            }),
            ..AppState::default()
        }
    }

    #[test]
    fn keys_map_to_mod_browser_inputs() {
        assert!(matches!(
            map_mod_browser_event(key(KeyCode::Char('v')), &state(false)),
            Some(Action::ModBrowser(BrowserInput::ToggleMcFilter))
        ));
        assert!(matches!(
            map_mod_browser_event(key(KeyCode::Char('v')), &state(true)),
            Some(Action::ModBrowser(BrowserInput::Type('v')))
        ));
        assert!(matches!(
            map_mod_browser_event(key(KeyCode::Esc), &state(false)),
            Some(Action::ModBrowser(BrowserInput::Close))
        ));
    }

    #[test]
    fn no_action_outside_the_browser() {
        let s = AppState::default();
        assert!(map_mod_browser_event(key(KeyCode::Char('j')), &s).is_none());
    }
}

// Render-side tests: text content survives icon-fetch failures.
#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::icons::IconService;
    use crate::mods::types::{ModBrowserFetchState, ModrinthSearchHit};
    use crate::tui::browser::SearchBrowser;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use ratatui_image::picker::Picker;
    use std::sync::Arc;

    fn fixture_hit() -> ModrinthSearchHit {
        ModrinthSearchHit {
            project_id: "AANobbMI".into(),
            slug: "sodium".into(),
            title: "Sodium".into(),
            description: "Lightweight rendering optimization mod for the Minecraft client".into(),
            downloads: 27_184_221,
            already_installed: false,
            icon_url: Some("https://cdn.modrinth.com/data/AANobbMI/icon.png".into()),
        }
    }

    fn state_with_browser(icons_enabled: bool, with_service: bool) -> AppState {
        let mut state = AppState {
            active_view: ActiveView::ModBrowser(SearchBrowser {
                search: "sodium".into(),
                results: vec![fixture_hit()],
                fetch_state: ModBrowserFetchState::Ready,
                ..SearchBrowser::new("main")
            }),
            icon_rendering_enabled: icons_enabled,
            ..AppState::default()
        };
        if with_service {
            // The test never asks the service to render, only to confirm
            // `try_get` returns None for an un-fetched key.
            let svc = IconService::new(Picker::halfblocks()).expect("test service");
            state.icon_service = Some(Arc::new(svc));
        }
        state
    }

    fn render_to_string(state: &AppState) -> String {
        let backend = TestBackend::new(120, 24);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = f.area();
            render_mod_browser(f, area, state);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let area = buf.area();
        let mut s = String::with_capacity((area.width as usize + 1) * area.height as usize);
        for y in 0..area.height {
            for x in 0..area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn detail_pane_text_renders_when_icons_disabled() {
        let s = state_with_browser(false, false);
        let out = render_to_string(&s);
        assert!(out.contains("Sodium"), "title must render\n{out}");
        assert!(
            out.contains("Lightweight rendering optimization"),
            "description must render\n{out}"
        );
        assert!(
            out.contains("Downloads: 27,184,221"),
            "downloads line must render\n{out}"
        );
        assert!(
            out.contains("[MC: ? (v=any)]"),
            "filter chip must render\n{out}"
        );
    }

    /// Icons enabled but the icon cache is empty for this project (fetch
    /// in flight or failed): the strip is carved, text still renders.
    #[test]
    fn detail_pane_text_renders_when_icon_fetch_pending_or_failed() {
        let s = state_with_browser(true, true);
        let out = render_to_string(&s);
        assert!(out.contains("Sodium"), "title must render\n{out}");
        assert!(
            out.contains("Lightweight rendering optimization"),
            "description must render even with empty icon LRU\n{out}"
        );
        assert!(
            out.contains("Downloads: 27,184,221"),
            "downloads line must still render below the icon strip\n{out}"
        );
    }

    /// Icons enabled but no service was constructed: text-only, no panic.
    #[test]
    fn detail_pane_text_renders_when_service_is_none() {
        let s = state_with_browser(true, false);
        let out = render_to_string(&s);
        assert!(out.contains("Sodium"), "title must render\n{out}");
        assert!(
            out.contains("Lightweight rendering optimization"),
            "description must render"
        );
    }
}
