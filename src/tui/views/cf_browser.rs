//! CurseForge browser -- CurseForge mods adapter for the shared search
//! browser (`crate::tui::browser`).
//!
//! The adapter supplies the wording, the MC / loader chips and the detail
//! pane body (authors, website; CurseForge has no inline latest version,
//! so the pane points at the file picker). Rows have no icon column.

use ratatui::crossterm::event::Event as CtEvent;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::Frame;

use crate::tui::app::{Action, ActiveView, AppState};
use crate::tui::browser::{self, thousands, BrowserLook, DetailView, FILTER_FOOTER_KEYS};

pub fn render_cf_browser(f: &mut Frame, area: Rect, state: &AppState) {
    let ActiveView::CfBrowser(b) = &state.active_view else {
        return;
    };
    let look = BrowserLook {
        title: format!("CurseForge Mods -- {}", b.slug),
        source: "CurseForge",
        search_target: "CurseForge".to_string(),
        noun: "mod",
        filter_chips: true,
        footer_keys: FILTER_FOOTER_KEYS,
        icon_rows: false,
    };
    let detail = DetailView {
        byline: b
            .detail
            .as_ref()
            .filter(|d| !d.authors.is_empty())
            .map(|d| {
                d.authors
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
        body: b.detail.as_ref().map(|d| {
            let mut lines = vec![
                Line::raw(d.summary.clone()),
                Line::raw(""),
                Line::raw(format!("Downloads: {}", thousands(d.download_count))),
                Line::raw("Latest: see Files (Enter)"),
            ];
            if !d.links.website_url.is_empty() {
                lines.push(Line::raw(format!("Website: {}", d.links.website_url)));
            }
            lines
        }),
    };
    browser::render(f, area, state, b, &look, detail);
}

/// Translate a crossterm event to an Action for the CfBrowser view. See
/// [`browser::map_event`] for the key map.
pub fn map_cf_browser_event(ev: CtEvent, state: &AppState) -> Option<Action> {
    let ActiveView::CfBrowser(b) = &state.active_view else {
        return None;
    };
    browser::map_event(ev, b.is_searching, true).map(Action::CfBrowser)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::curseforge::types::CurseForgeSearchHit;
    use crate::mods::types::ModBrowserFetchState;
    use crate::tui::app::update;
    use crate::tui::browser::{BrowserInput, SearchBrowser};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn state() -> AppState {
        AppState {
            active_view: ActiveView::CfBrowser(SearchBrowser {
                fetch_state: ModBrowserFetchState::Ready,
                results: vec![fx_hit(443959, "Sodium")],
                ..SearchBrowser::new("foo")
            }),
            ..AppState::default()
        }
    }

    fn fx_hit(id: u64, name: &str) -> CurseForgeSearchHit {
        CurseForgeSearchHit {
            id,
            slug: name.into(),
            name: name.into(),
            summary: String::new(),
            download_count: 0,
            categories: Vec::new(),
            logo: None,
            already_installed: false,
        }
    }

    fn press(s: &mut AppState, code: KeyCode) {
        if let Some(action) = map_cf_browser_event(key(code), s) {
            let _ = update(s, action);
        }
    }

    fn browser(
        s: &AppState,
    ) -> &SearchBrowser<CurseForgeSearchHit, crate::mods::curseforge::types::CurseForgeProjectDetail>
    {
        match &s.active_view {
            ActiveView::CfBrowser(b) => b,
            other => panic!("expected CfBrowser, got {other:?}"),
        }
    }

    /// Regression: the CurseForge browser used to consume v/l/j/k as
    /// commands while the query was empty, so a query could not start with
    /// them. It now shares the `/` search mode with the other browsers.
    #[test]
    fn query_can_start_with_v_l_j_k() {
        for c in ['v', 'l', 'j', 'k'] {
            let mut s = state();
            press(&mut s, KeyCode::Char('/'));
            press(&mut s, KeyCode::Char(c));
            press(&mut s, KeyCode::Char('x'));
            let b = browser(&s);
            assert_eq!(b.search, format!("{c}x"));
            assert!(!b.filters.mc_any && !b.filters.loader_any);
        }
    }

    #[test]
    fn browse_mode_letters_are_commands() {
        let s = state();
        assert!(matches!(
            map_cf_browser_event(key(KeyCode::Char('v')), &s),
            Some(Action::CfBrowser(BrowserInput::ToggleMcFilter))
        ));
        assert!(matches!(
            map_cf_browser_event(key(KeyCode::Char('j')), &s),
            Some(Action::CfBrowser(BrowserInput::Move(1)))
        ));
        assert!(matches!(
            map_cf_browser_event(key(KeyCode::Esc), &s),
            Some(Action::CfBrowser(BrowserInput::Close))
        ));
    }

    #[test]
    fn esc_in_search_mode_returns_to_browse_mode() {
        let mut s = state();
        press(&mut s, KeyCode::Char('/'));
        press(&mut s, KeyCode::Char('a'));
        press(&mut s, KeyCode::Esc);
        let b = browser(&s);
        assert!(!b.is_searching);
        assert!(b.search.is_empty());
        press(&mut s, KeyCode::Esc);
        assert!(matches!(s.active_view, ActiveView::InstanceList { .. }));
    }

    #[test]
    fn enter_fetches_the_selected_mod() {
        let mut s = state();
        let action = map_cf_browser_event(key(KeyCode::Enter), &s).unwrap();
        let effects = update(&mut s, action);
        assert!(matches!(
            effects.as_slice(),
            [crate::tui::app::Effect::FetchCfMod { slug, mod_id: 443959 }] if slug == "foo"
        ));
    }

    #[test]
    fn enter_noop_when_results_empty() {
        let mut s = AppState {
            active_view: ActiveView::CfBrowser(SearchBrowser::new("foo")),
            ..AppState::default()
        };
        let action = map_cf_browser_event(key(KeyCode::Enter), &s).unwrap();
        assert!(update(&mut s, action).is_empty());
    }

    #[test]
    fn paste_event_emits_paste_input() {
        let s = state();
        let pasted = "create big cannons".to_string();
        match map_cf_browser_event(CtEvent::Paste(pasted.clone()), &s) {
            Some(Action::CfBrowser(BrowserInput::Paste(got))) => assert_eq!(got, pasted),
            other => panic!("expected CfBrowser(Paste), got {other:?}"),
        }
    }
}
