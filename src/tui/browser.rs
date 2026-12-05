//! Search browser -- the behaviour shared by every catalogue browser
//! (Modrinth mods, Modrinth resource/shader packs, CurseForge mods).
//!
//! One module owns the vim-style browse/search modes, the query buffer,
//! selection and scroll, the MC / loader filter chips, fetch state, the
//! key map and the split-pane rendering. Each catalogue is an adapter that
//! supplies its hit type, its detail type, which filters apply and what
//! Enter / Esc mean (see `update_*_browser` in `app.rs` and the thin
//! `render_*` / `map_*_event` functions in `views/`).
//!
//! Interface:
//!  - [`map_event`] turns a terminal event into a [`BrowserInput`].
//!  - [`SearchBrowser::apply`] applies an input and returns a
//!    [`BrowserOutcome`] telling the adapter what to do next (re-run the
//!    search, prefetch the new selection's icon, activate, close).
//!  - [`SearchBrowser::load_results`] / [`SearchBrowser::fail`] take the
//!    async search result.
//!  - [`render`] draws the browser given a [`BrowserLook`] and the
//!    adapter's [`DetailView`].

use ratatui::crossterm::event::{Event as CtEvent, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::Image;

use crate::config::{ActionKey, Keybinds, Palette};
use crate::icons::IconSource;
use crate::mods::curseforge::types::CurseForgeSearchHit;
use crate::mods::types::{ModBrowserFetchState, ModrinthSearchHit};
use crate::tui::app::AppState;

/// One user intent inside a browser, independent of the catalogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserInput {
    /// Move the highlighted row by `delta` (saturating at both ends).
    Move(isize),
    /// Enter search mode (`/`).
    BeginSearch,
    /// Leave search mode and clear the query (Esc while searching).
    ExitSearch,
    /// Append a typed character to the query.
    Type(char),
    /// Append a bracketed-paste payload; also enters search mode.
    Paste(String),
    /// Pop the last character of the query.
    Backspace,
    /// Toggle the MC-version chip between the instance version and "any".
    ToggleMcFilter,
    /// Toggle the loader chip between the instance loader and "any".
    ToggleLoaderFilter,
    /// Enter on the highlighted row.
    Activate,
    /// Esc in browse mode: leave the browser.
    Close,
}

/// What the catalogue adapter must do after [`SearchBrowser::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserOutcome {
    /// Nothing beyond the state change already made.
    Nothing,
    /// Query or filters changed: re-run the search.
    Search,
    /// The highlighted row changed.
    SelectionChanged,
    /// Enter on the highlighted row (the row may be absent).
    Activate,
    /// Leave the browser.
    Close,
}

/// Filter chips. `false` means "use the instance's value".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BrowserFilters {
    pub mc_any: bool,
    pub loader_any: bool,
}

/// State of one open browser. `H` is the catalogue's search hit, `D` its
/// project detail (`()` when the catalogue has none).
#[derive(Debug, Clone)]
pub struct SearchBrowser<H, D = ()> {
    /// Instance the browser installs into.
    pub slug: String,
    pub search: String,
    /// Vim-style explicit search mode. `false` = browse: arrows / `j`/`k`
    /// nav, `v`/`l` toggle filter chips, Enter activates, `/` enters
    /// search, Esc closes. `true` = search: every printable char types
    /// into `search`, Backspace pops, Esc returns to browse mode. This is
    /// what lets a query start with `v`/`l`/`j`/`k`.
    pub is_searching: bool,
    pub filters: BrowserFilters,
    pub results: Vec<H>,
    pub selected: usize,
    /// Top of the viewport for the icon-row render path. Reset to 0 on
    /// every new result set.
    pub scroll_offset: usize,
    pub fetch_state: ModBrowserFetchState,
    /// Cached detail for the highlighted project, if the catalogue has one.
    pub detail: Option<D>,
}

/// Row-count guess used for scroll math at update time; the render path
/// clamps again against the real viewport.
const VISIBLE_ROWS_GUESS: usize = 8;

impl<H, D> SearchBrowser<H, D> {
    /// A freshly opened browser: browse mode, empty query, loading.
    pub fn new(slug: impl Into<String>) -> Self {
        Self {
            slug: slug.into(),
            search: String::new(),
            is_searching: false,
            filters: BrowserFilters::default(),
            results: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            fetch_state: ModBrowserFetchState::Loading,
            detail: None,
        }
    }

    pub fn selected_hit(&self) -> Option<&H> {
        self.results.get(self.selected)
    }

    /// Apply one input and report what the adapter should do next.
    pub fn apply(&mut self, input: BrowserInput) -> BrowserOutcome {
        match input {
            BrowserInput::Move(delta) => {
                let len = self.results.len();
                if len == 0 {
                    return BrowserOutcome::Nothing;
                }
                let idx = (self.selected as isize + delta).clamp(0, len as isize - 1) as usize;
                self.selected = idx;
                self.scroll_offset =
                    next_scroll_offset(idx, self.scroll_offset, VISIBLE_ROWS_GUESS, len);
                BrowserOutcome::SelectionChanged
            }
            BrowserInput::BeginSearch => {
                self.is_searching = true;
                BrowserOutcome::Nothing
            }
            BrowserInput::ExitSearch => {
                self.is_searching = false;
                let had_query = !self.search.is_empty();
                self.search.clear();
                if had_query {
                    BrowserOutcome::Search
                } else {
                    BrowserOutcome::Nothing
                }
            }
            BrowserInput::Type(c) => {
                self.search.push(c);
                BrowserOutcome::Search
            }
            BrowserInput::Paste(s) => {
                self.is_searching = true;
                self.search.push_str(&s);
                BrowserOutcome::Search
            }
            BrowserInput::Backspace => {
                self.search.pop();
                BrowserOutcome::Search
            }
            BrowserInput::ToggleMcFilter => {
                self.filters.mc_any = !self.filters.mc_any;
                BrowserOutcome::Search
            }
            BrowserInput::ToggleLoaderFilter => {
                self.filters.loader_any = !self.filters.loader_any;
                BrowserOutcome::Search
            }
            BrowserInput::Activate => BrowserOutcome::Activate,
            BrowserInput::Close => BrowserOutcome::Close,
        }
    }

    /// Take a result set: ready state, selection clamped, scroll at top.
    pub fn load_results(&mut self, hits: Vec<H>) {
        let len = hits.len();
        self.results = hits;
        self.fetch_state = ModBrowserFetchState::Ready;
        self.selected = self.selected.min(len.saturating_sub(1));
        self.scroll_offset = 0;
    }

    pub fn fail(&mut self, message: String) {
        self.fetch_state = ModBrowserFetchState::Error(message);
    }
}

/// Recompute the scroll offset after a selection change so `selected`
/// stays inside `[offset, offset + visible_rows)` and the offset stays
/// inside `[0, results_len - visible_rows]`.
pub(crate) fn next_scroll_offset(
    selected: usize,
    current_offset: usize,
    visible_rows: usize,
    results_len: usize,
) -> usize {
    if visible_rows == 0 {
        return 0;
    }
    let mut offset = current_offset;
    if selected >= offset + visible_rows {
        offset = selected + 1 - visible_rows;
    }
    if selected < offset {
        offset = selected;
    }
    let max_offset = results_len.saturating_sub(visible_rows);
    offset.min(max_offset)
}

/// Translate a terminal event into a browser input.
///
/// - **Browse mode** (`is_searching == false`): Up/Down/`j`/`k` move,
///   Enter activates, Esc closes. The configured `browser_begin_search`
///   key (default `/`) begins search and `browser_toggle_mc_filter` /
///   `browser_toggle_loader_filter` (default `v` / `l`) toggle the filter
///   chips (only when `filter_chips`); configured keys win over `j`/`k`.
///   Other keys are ignored.
/// - **Search mode**: Up/Down move, Enter activates, Esc exits search,
///   Backspace pops, every printable char types.
/// - Bracketed paste always types (and enters search mode).
///
/// Catalogue-specific browse keys (e.g. `D` in the pack browser) are
/// handled by the adapter before calling this.
pub fn map_event(
    ev: CtEvent,
    is_searching: bool,
    filter_chips: bool,
    keys: &Keybinds,
) -> Option<BrowserInput> {
    let key = match ev {
        CtEvent::Paste(s) => return Some(BrowserInput::Paste(s)),
        CtEvent::Key(key) => key,
        _ => return None,
    };
    let plain = !key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Up => return Some(BrowserInput::Move(-1)),
        KeyCode::Down => return Some(BrowserInput::Move(1)),
        KeyCode::Enter => return Some(BrowserInput::Activate),
        KeyCode::Esc if is_searching => return Some(BrowserInput::ExitSearch),
        KeyCode::Esc => return Some(BrowserInput::Close),
        KeyCode::Backspace if is_searching => return Some(BrowserInput::Backspace),
        KeyCode::Char(c) if is_searching && plain => return Some(BrowserInput::Type(c)),
        _ if is_searching => return None,
        _ => {}
    }
    if keys.matches(ActionKey::BrowserBeginSearch, &key) {
        return Some(BrowserInput::BeginSearch);
    }
    if filter_chips && keys.matches(ActionKey::BrowserToggleMcFilter, &key) {
        return Some(BrowserInput::ToggleMcFilter);
    }
    if filter_chips && keys.matches(ActionKey::BrowserToggleLoaderFilter, &key) {
        return Some(BrowserInput::ToggleLoaderFilter);
    }
    match key.code {
        KeyCode::Char('k') if plain => Some(BrowserInput::Move(-1)),
        KeyCode::Char('j') if plain => Some(BrowserInput::Move(1)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// What the shared renderer needs to know about a search hit.
pub trait BrowserHit {
    fn title(&self) -> &str;
    fn summary(&self) -> &str;
    fn downloads(&self) -> u64;
    fn already_installed(&self) -> bool;
    /// Key into the icon cache.
    fn icon_key(&self) -> (IconSource, String);
}

impl BrowserHit for ModrinthSearchHit {
    fn title(&self) -> &str {
        &self.title
    }
    fn summary(&self) -> &str {
        &self.description
    }
    fn downloads(&self) -> u64 {
        self.downloads
    }
    fn already_installed(&self) -> bool {
        self.already_installed
    }
    fn icon_key(&self) -> (IconSource, String) {
        (IconSource::Modrinth, self.project_id.clone())
    }
}

impl BrowserHit for CurseForgeSearchHit {
    fn title(&self) -> &str {
        &self.name
    }
    fn summary(&self) -> &str {
        &self.summary
    }
    fn downloads(&self) -> u64 {
        self.download_count
    }
    fn already_installed(&self) -> bool {
        self.already_installed
    }
    fn icon_key(&self) -> (IconSource, String) {
        (IconSource::Curseforge, self.id.to_string())
    }
}

/// Catalogue-specific wording and layout switches.
pub(crate) struct BrowserLook<'a> {
    /// Header text, e.g. `Mods -- main`.
    pub title: String,
    /// Service name for loading / error placeholders.
    pub source: &'a str,
    /// What `/` searches, shown in the placeholder.
    pub search_target: String,
    /// Singular item noun: `mod`, `pack`.
    pub noun: &'a str,
    /// Show the MC / loader chips in the header and their keys in the
    /// footer.
    pub filter_chips: bool,
    /// Catalogue keys shown in the footer between nav and `Esc back`.
    pub footer_keys: &'a str,
    /// Use the icon-row results list when icons are enabled.
    pub icon_rows: bool,
}

/// The detail pane content the adapter derives from its detail type.
pub(crate) struct DetailView {
    /// `by ...` line under the title.
    pub byline: Option<String>,
    /// Body lines below the divider. `None` falls back to the hit's
    /// summary and download count.
    pub body: Option<Vec<Line<'static>>>,
}

pub(crate) fn render<H: BrowserHit, D>(
    f: &mut Frame,
    area: Rect,
    state: &AppState,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
    detail: DetailView,
) {
    let palette = &state.config.colors;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(f, chunks[0], state, browser, look);
    render_search_bar(f, chunks[1], state, browser, look);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(chunks[2]);
    if look.icon_rows && state.icon_rendering_enabled {
        render_results_rich(f, body[0], state, browser, look);
    } else {
        render_results_list(f, body[0], palette, browser, look);
    }
    render_detail(f, body[1], state, browser, look, detail);

    let keys = &state.config.keybinds;
    let mut catalogue_keys = Vec::new();
    if look.filter_chips {
        catalogue_keys.push(format!(
            "{} MC-filter  {} loader-filter",
            keys.label(ActionKey::BrowserToggleMcFilter),
            keys.label(ActionKey::BrowserToggleLoaderFilter)
        ));
    }
    if !look.footer_keys.is_empty() {
        catalogue_keys.push(look.footer_keys.to_string());
    }
    let catalogue_keys = catalogue_keys.join("  ");
    let footer = if browser.search.is_empty() {
        format!("↑/k ↓/j  Enter install  {catalogue_keys}  Esc back")
    } else {
        format!("↑/k ↓/j  Enter install  {catalogue_keys}  Esc back  Backspace clear")
    };
    f.render_widget(
        Paragraph::new(footer).style(Style::default().add_modifier(Modifier::DIM)),
        chunks[3],
    );
}

fn dim(palette: &Palette) -> Style {
    Style::default()
        .fg(palette.dim.to_color())
        .add_modifier(Modifier::DIM)
}

fn render_header<H, D>(
    f: &mut Frame,
    area: Rect,
    state: &AppState,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
) {
    let palette = &state.config.colors;
    let block = crate::tui::theme::block(palette).title(format!(" {} ", look.title));
    if !look.filter_chips {
        f.render_widget(Paragraph::new(look.title.clone()).block(block), area);
        return;
    }
    let inst = state.instances.iter().find(|m| m.slug == browser.slug);
    let inst_mc = inst
        .map(|m| m.mc_version_id.clone())
        .unwrap_or_else(|| "?".to_string());
    let inst_loader = inst
        .and_then(|m| m.loader.as_ref().map(|l| loader_kind_str(l.kind)))
        .unwrap_or("vanilla");
    let accent = Style::default().fg(palette.accent.to_color());
    let keys = &state.config.keybinds;
    let chip = |any: bool, label: &str, current: &str, key: String| {
        if any {
            Span::styled(format!("[{label}: any ({key}=any)]"), accent)
        } else {
            Span::styled(format!("[{label}: {current} ({key}=any)]"), dim(palette))
        }
    };
    let line = Line::from(vec![
        Span::styled(format!("{}    ", look.title), Style::default()),
        chip(
            browser.filters.mc_any,
            "MC",
            &inst_mc,
            keys.label(ActionKey::BrowserToggleMcFilter),
        ),
        Span::raw("  "),
        chip(
            browser.filters.loader_any,
            "Loader",
            inst_loader,
            keys.label(ActionKey::BrowserToggleLoaderFilter),
        ),
    ]);
    f.render_widget(Paragraph::new(line).block(block), area);
}

fn render_search_bar<H, D>(
    f: &mut Frame,
    area: Rect,
    state: &AppState,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
) {
    // Browse mode uses the `dim` slot, search mode `accent`. The hint uses
    // the configured key label so rebinding `browser_begin_search` shows up
    // here; `Esc` is literal because exit-search is not configurable.
    let palette = &state.config.colors;
    let search_label = state.config.keybinds.label(ActionKey::BrowserBeginSearch);
    let search = &browser.search;
    let (text, style) = if browser.is_searching {
        (
            format!("search: {search}_"),
            Style::default().fg(palette.accent.to_color()),
        )
    } else if search.is_empty() {
        (
            format!("press {search_label} to search {}", look.search_target),
            dim(palette),
        )
    } else {
        (
            format!("search: {search}"),
            Style::default().fg(palette.text.to_color()),
        )
    };
    let (title, border) = if browser.is_searching {
        ("Search [Esc]".to_string(), palette.accent.to_color())
    } else {
        (format!("Search [{search_label}]"), palette.dim.to_color())
    };
    let para = Paragraph::new(text).style(style).block(
        crate::tui::theme::block(palette)
            .title(title)
            .border_style(Style::default().fg(border)),
    );
    f.render_widget(para, area);
}

/// Loading / error / empty placeholder for the results pane. Returns
/// true when one was drawn.
fn render_placeholder(
    f: &mut Frame,
    inner: Rect,
    palette: &Palette,
    fetch_state: &ModBrowserFetchState,
    empty: bool,
    look: &BrowserLook,
) -> bool {
    let text = match fetch_state {
        ModBrowserFetchState::Loading => format!("Searching {}...", look.source),
        ModBrowserFetchState::Error(_) => {
            format!("Failed to reach {} -- check network", look.source)
        }
        ModBrowserFetchState::Ready if empty => format!("No {}s found", look.noun),
        ModBrowserFetchState::Ready => return false,
    };
    let style = match fetch_state {
        ModBrowserFetchState::Error(_) => Style::default(),
        _ => dim(palette),
    };
    f.render_widget(Paragraph::new(text).style(style), inner);
    true
}

fn row_title_line<H: BrowserHit>(
    hit: &H,
    selected: bool,
    max_name_w: impl Fn(usize) -> usize,
    palette: &Palette,
) -> Line<'static> {
    let installed_suffix = if hit.already_installed() {
        "   ✓ installed"
    } else {
        ""
    };
    let cursor_glyph = if selected { " ▶" } else { "" };
    let name = truncate(
        hit.title(),
        max_name_w(installed_suffix.len() + cursor_glyph.len()),
    );
    if hit.already_installed() {
        Line::from(vec![
            Span::raw(name),
            Span::styled(
                installed_suffix.to_string(),
                Style::default().fg(palette.success.to_color()),
            ),
            Span::raw(cursor_glyph.to_string()),
        ])
    } else {
        Line::from(vec![Span::raw(name), Span::raw(cursor_glyph.to_string())])
    }
}

/// Plain `List` + `ListState` path, used when icons are off (and always
/// for catalogues without icon rows).
fn render_results_list<H: BrowserHit, D>(
    f: &mut Frame,
    area: Rect,
    palette: &Palette,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
) {
    let block = crate::tui::theme::block(palette).title(" Results ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let results = &browser.results;
    if render_placeholder(
        f,
        inner,
        palette,
        &browser.fetch_state,
        results.is_empty(),
        look,
    ) {
        return;
    }

    let width = inner.width as usize;
    let items: Vec<ListItem> = results
        .iter()
        .enumerate()
        .map(|(i, hit)| {
            let is_selected = i == browser.selected;
            let line1 = row_title_line(
                hit,
                is_selected,
                |suffix| width.saturating_sub(suffix + 1),
                palette,
            );
            let desc = truncate(hit.summary(), width.saturating_sub(3));
            let line2 = Line::from(Span::styled(format!("  {desc}"), dim(palette)));
            let style = if is_selected {
                Style::default().bg(palette.selected_bg.to_color())
            } else {
                Style::default()
            };
            ListItem::new(vec![line1, line2]).style(style)
        })
        .collect();

    let mut list_state = ratatui::widgets::ListState::default();
    list_state.select(Some(browser.selected));
    f.render_stateful_widget(List::new(items), inner, &mut list_state);
}

/// Icon-row path: each visible row is `[icon 3w] [gutter 1w] [text]`, with
/// a hand-rolled scroll offset from `browser.scroll_offset`.
fn render_results_rich<H: BrowserHit, D>(
    f: &mut Frame,
    area: Rect,
    state: &AppState,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
) {
    let palette = &state.config.colors;
    let block = crate::tui::theme::block(palette).title(" Results ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let results = &browser.results;
    if render_placeholder(
        f,
        inner,
        palette,
        &browser.fetch_state,
        results.is_empty(),
        look,
    ) {
        return;
    }

    let row_h: u16 = 2;
    let visible_rows = (inner.height / row_h) as usize;
    if visible_rows == 0 {
        return;
    }
    let offset = browser
        .scroll_offset
        .min(results.len().saturating_sub(visible_rows));
    let row_rects =
        Layout::vertical((0..visible_rows).map(|_| Constraint::Length(row_h))).split(inner);

    for (visible_i, &row_rect) in row_rects.iter().enumerate() {
        let i = offset + visible_i;
        let Some(hit) = results.get(i) else {
            break;
        };
        let is_selected = i == browser.selected;
        if is_selected {
            let highlight =
                Block::default().style(Style::default().bg(palette.selected_bg.to_color()));
            f.render_widget(highlight, row_rect);
        }
        let cols = Layout::horizontal([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(row_rect);
        // Cache miss is silent: fetches are dispatched by the update arms.
        if let Some(svc) = &state.icon_service {
            let (source, id) = hit.icon_key();
            if let Some(proto) = svc.try_get(source, &id, crate::icons::list_row_icon_target_rect())
            {
                f.render_widget(Image::new(&proto), cols[0]);
            }
        }
        let width = cols[2].width as usize;
        let line1 = row_title_line(
            hit,
            is_selected,
            |suffix| width.saturating_sub(suffix),
            palette,
        );
        let line2 = Line::from(Span::styled(truncate(hit.summary(), width), dim(palette)));
        f.render_widget(Paragraph::new(vec![line1, line2]), cols[2]);
    }
}

fn render_detail<H: BrowserHit, D>(
    f: &mut Frame,
    area: Rect,
    state: &AppState,
    browser: &SearchBrowser<H, D>,
    look: &BrowserLook,
    detail: DetailView,
) {
    let palette = &state.config.colors;
    let dim_style = dim(palette);
    let block = crate::tui::theme::block(palette).title(" Detail ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(hit) = browser.selected_hit() else {
        let text = format!("Select a {} to see details", look.noun);
        f.render_widget(Paragraph::new(text).style(dim_style), inner);
        return;
    };

    // With icons on, carve a top strip for the avatar with the title and
    // byline to its right; the body renders below.
    let (icon_strip, body_area) = if state.icon_rendering_enabled && inner.height >= 5 {
        let strips = Layout::vertical([Constraint::Length(4), Constraint::Min(0)]).split(inner);
        (Some(strips[0]), strips[1])
    } else {
        (None, inner)
    };

    let title = Line::from(Span::styled(
        hit.title().to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    let byline = detail
        .byline
        .map(|b| Line::from(Span::styled(format!("by {b}"), dim_style)));

    let mut lines: Vec<Line> = Vec::new();
    if let Some(strip) = icon_strip {
        let cols = Layout::horizontal([
            Constraint::Length(8),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(strip);
        if let Some(svc) = &state.icon_service {
            let (source, id) = hit.icon_key();
            if let Some(proto) = svc.try_get(source, &id, crate::icons::detail_icon_target_rect()) {
                f.render_widget(Image::new(&proto), cols[0]);
            }
        }
        let header: Vec<Line> = std::iter::once(title).chain(byline).collect();
        f.render_widget(Paragraph::new(header), cols[2]);
    } else {
        lines.push(title);
        lines.extend(byline);
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(body_area.width.max(1) as usize),
        dim_style,
    )));
    match detail.body {
        Some(body) => lines.extend(body),
        None => {
            lines.push(Line::raw(hit.summary().to_string()));
            lines.push(Line::raw(""));
            lines.push(Line::raw(format!(
                "Downloads: {}",
                thousands(hit.downloads())
            )));
            if let ModBrowserFetchState::Error(_) = browser.fetch_state {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(
                    "Could not load details -- check network".to_string(),
                    dim_style,
                )));
            }
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
}

/// Truncate `s` to at most `max_w` columns, appending `…` if truncated.
fn truncate(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let cut: String = chars[..max_w.saturating_sub(1)].iter().collect();
    format!("{cut}…")
}

/// Format a number with comma thousands separators (`312,448,221`).
pub(crate) fn thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 3);
    for (i, b) in bytes.iter().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(b',');
        }
        out.push(*b);
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

fn loader_kind_str(kind: crate::domain::instance::ModloaderKind) -> &'static str {
    use crate::domain::instance::ModloaderKind;
    match kind {
        ModloaderKind::Fabric => "fabric",
        ModloaderKind::Quilt => "quilt",
        ModloaderKind::Forge => "forge",
        ModloaderKind::NeoForge => "neoforge",
        ModloaderKind::Vanilla => "vanilla",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn kb() -> Keybinds {
        Keybinds::default()
    }

    fn browser(results: usize) -> SearchBrowser<u32> {
        SearchBrowser {
            results: (0..results as u32).collect(),
            fetch_state: ModBrowserFetchState::Ready,
            ..SearchBrowser::new("main")
        }
    }

    #[test]
    fn browse_mode_keys_are_commands() {
        let m = |c| map_event(key(KeyCode::Char(c)), false, true, &kb());
        assert_eq!(m('j'), Some(BrowserInput::Move(1)));
        assert_eq!(m('k'), Some(BrowserInput::Move(-1)));
        assert_eq!(m('v'), Some(BrowserInput::ToggleMcFilter));
        assert_eq!(m('l'), Some(BrowserInput::ToggleLoaderFilter));
        assert_eq!(m('/'), Some(BrowserInput::BeginSearch));
        assert_eq!(m('x'), None);
        assert_eq!(
            map_event(key(KeyCode::Esc), false, true, &kb()),
            Some(BrowserInput::Close)
        );
    }

    /// Regression: the browser used to hard-code `/`, `v` and `l` and
    /// ignore the `browser_*` keybind settings.
    #[test]
    fn browse_mode_honours_configured_binds() {
        let kb: Keybinds = toml::from_str(
            r#"
            browser_begin_search = "?"
            browser_toggle_mc_filter = "Ctrl+v"
            browser_toggle_loader_filter = "L"
            "#,
        )
        .unwrap();
        let m = |code, mods| map_event(CtEvent::Key(KeyEvent::new(code, mods)), false, true, &kb);
        let none = KeyModifiers::NONE;
        assert_eq!(m(KeyCode::Char('?'), none), Some(BrowserInput::BeginSearch));
        assert_eq!(
            m(KeyCode::Char('?'), KeyModifiers::SHIFT),
            Some(BrowserInput::BeginSearch)
        );
        assert_eq!(
            m(KeyCode::Char('v'), KeyModifiers::CONTROL),
            Some(BrowserInput::ToggleMcFilter)
        );
        assert_eq!(
            m(KeyCode::Char('L'), KeyModifiers::SHIFT),
            Some(BrowserInput::ToggleLoaderFilter)
        );
        // The defaults no longer act.
        for c in ['/', 'v', 'l'] {
            assert_eq!(m(KeyCode::Char(c), none), None, "{c}");
        }
        // Navigation and search-mode typing are unchanged.
        assert_eq!(m(KeyCode::Char('j'), none), Some(BrowserInput::Move(1)));
        assert_eq!(
            map_event(key(KeyCode::Char('?')), true, true, &kb),
            Some(BrowserInput::Type('?'))
        );
    }

    #[test]
    fn filter_keys_ignored_without_chips() {
        assert_eq!(
            map_event(key(KeyCode::Char('v')), false, false, &kb()),
            None
        );
        assert_eq!(
            map_event(key(KeyCode::Char('l')), false, false, &kb()),
            None
        );
    }

    #[test]
    fn search_mode_types_every_letter() {
        for c in ['v', 'l', 'j', 'k', '/', 'D'] {
            assert_eq!(
                map_event(key(KeyCode::Char(c)), true, true, &kb()),
                Some(BrowserInput::Type(c))
            );
        }
        assert_eq!(
            map_event(key(KeyCode::Esc), true, true, &kb()),
            Some(BrowserInput::ExitSearch)
        );
        assert_eq!(
            map_event(key(KeyCode::Backspace), true, true, &kb()),
            Some(BrowserInput::Backspace)
        );
    }

    #[test]
    fn arrows_and_enter_work_in_both_modes() {
        for searching in [false, true] {
            assert_eq!(
                map_event(key(KeyCode::Up), searching, true, &kb()),
                Some(BrowserInput::Move(-1))
            );
            assert_eq!(
                map_event(key(KeyCode::Down), searching, true, &kb()),
                Some(BrowserInput::Move(1))
            );
            assert_eq!(
                map_event(key(KeyCode::Enter), searching, true, &kb()),
                Some(BrowserInput::Activate)
            );
        }
    }

    #[test]
    fn backspace_ignored_in_browse_mode() {
        assert_eq!(map_event(key(KeyCode::Backspace), false, true, &kb()), None);
    }

    #[test]
    fn paste_maps_in_both_modes() {
        for searching in [false, true] {
            assert_eq!(
                map_event(CtEvent::Paste("fabric api".into()), searching, true, &kb()),
                Some(BrowserInput::Paste("fabric api".into()))
            );
        }
    }

    #[test]
    fn ctrl_letters_are_ignored() {
        let ev = CtEvent::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(map_event(ev.clone(), false, true, &kb()), None);
        assert_eq!(map_event(ev, true, true, &kb()), None);
    }

    /// A query may start with any of the command letters: `/` then the
    /// letter types it instead of running the command.
    #[test]
    fn query_can_start_with_command_letters() {
        for c in ['v', 'l', 'j', 'k'] {
            let mut b = browser(3);
            let begin = map_event(key(KeyCode::Char('/')), b.is_searching, true, &kb()).unwrap();
            assert_eq!(b.apply(begin), BrowserOutcome::Nothing);
            let typed = map_event(key(KeyCode::Char(c)), b.is_searching, true, &kb()).unwrap();
            assert_eq!(b.apply(typed), BrowserOutcome::Search);
            assert_eq!(b.search, c.to_string());
            assert_eq!(b.filters, BrowserFilters::default());
            assert_eq!(b.selected, 0);
        }
    }

    #[test]
    fn move_saturates_and_scrolls() {
        let mut b = browser(20);
        assert_eq!(
            b.apply(BrowserInput::Move(-1)),
            BrowserOutcome::SelectionChanged
        );
        assert_eq!(b.selected, 0);
        for _ in 0..30 {
            b.apply(BrowserInput::Move(1));
        }
        assert_eq!(b.selected, 19);
        assert_eq!(b.scroll_offset, 12);
    }

    #[test]
    fn move_on_empty_results_is_nothing() {
        let mut b = browser(0);
        assert_eq!(b.apply(BrowserInput::Move(1)), BrowserOutcome::Nothing);
        assert_eq!(b.selected, 0);
    }

    #[test]
    fn exit_search_clears_and_researches_only_if_query_was_set() {
        let mut b = browser(1);
        b.apply(BrowserInput::BeginSearch);
        assert_eq!(b.apply(BrowserInput::ExitSearch), BrowserOutcome::Nothing);
        b.apply(BrowserInput::BeginSearch);
        b.apply(BrowserInput::Type('a'));
        assert_eq!(b.apply(BrowserInput::ExitSearch), BrowserOutcome::Search);
        assert!(b.search.is_empty());
        assert!(!b.is_searching);
    }

    #[test]
    fn paste_enters_search_mode() {
        let mut b = browser(0);
        assert_eq!(
            b.apply(BrowserInput::Paste("sodium".into())),
            BrowserOutcome::Search
        );
        assert!(b.is_searching);
        assert_eq!(b.search, "sodium");
    }

    #[test]
    fn toggles_flip_filters() {
        let mut b = browser(0);
        assert_eq!(
            b.apply(BrowserInput::ToggleMcFilter),
            BrowserOutcome::Search
        );
        assert!(b.filters.mc_any);
        b.apply(BrowserInput::ToggleLoaderFilter);
        b.apply(BrowserInput::ToggleLoaderFilter);
        assert!(!b.filters.loader_any);
    }

    #[test]
    fn load_results_clamps_selection_and_resets_scroll() {
        let mut b = browser(20);
        b.selected = 15;
        b.scroll_offset = 9;
        b.load_results(vec![1, 2, 3]);
        assert_eq!(b.selected, 2);
        assert_eq!(b.scroll_offset, 0);
        assert_eq!(b.fetch_state, ModBrowserFetchState::Ready);
        b.load_results(Vec::new());
        assert_eq!(b.selected, 0);
    }

    #[test]
    fn truncate_appends_ellipsis() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("ab", 4), "ab");
        assert_eq!(truncate("abcdef", 1), "…");
        assert_eq!(truncate("abcdef", 0), "");
    }

    #[test]
    fn thousands_groups_correctly() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(312_448_221), "312,448,221");
    }

    mod scroll_math {
        use super::super::next_scroll_offset;

        #[test]
        fn no_change_when_selection_inside_viewport() {
            assert_eq!(next_scroll_offset(3, 0, 8, 50), 0);
        }

        #[test]
        fn scrolls_down_when_selection_passes_bottom() {
            assert_eq!(next_scroll_offset(8, 0, 8, 50), 1);
        }

        #[test]
        fn scrolls_up_when_selection_passes_top() {
            assert_eq!(next_scroll_offset(5, 10, 8, 50), 5);
        }

        #[test]
        fn clamps_offset_to_results_len() {
            assert_eq!(next_scroll_offset(9, 0, 8, 10), 2);
        }

        #[test]
        fn handles_empty_results_safely() {
            assert_eq!(next_scroll_offset(0, 0, 8, 0), 0);
        }

        #[test]
        fn handles_zero_visible_rows_safely() {
            assert_eq!(next_scroll_offset(5, 3, 0, 50), 0);
        }

        #[test]
        fn last_row_visible_at_max_offset() {
            assert_eq!(next_scroll_offset(49, 0, 8, 50), 42);
        }
    }
}
