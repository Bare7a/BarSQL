// A diagram's search box: what's typed, the boxes it finds, best first, and the hit in view.
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::*;

use crate::form;
use crate::i18n::{t, t_with};
use crate::tokens::TEXT_XS;

pub struct Search {
    input: Entity<InputState>,
    query: String,
    pub matches: Vec<usize>,
    hit: usize,
}

impl Search {
    // Enter and Shift+Enter step through what `rank` finds, and `show` brings each into view; `rank` is None while
    // there's nothing to search yet.
    pub fn new<V: 'static>(
        placeholder: SharedString,
        get: fn(&mut V) -> &mut Search,
        rank: fn(&V, &str, &App) -> Option<Vec<usize>>,
        show: fn(&mut V, usize, &Window, &mut Context<V>),
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> (Self, Subscription) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(&input, window, move |this, input, event: &InputEvent, window, cx| {
            let hit = match event {
                // Enter sends Change too, with the same text, which keeps the hit.
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    if query == get(this).query {
                        return;
                    }
                    let Some(matches) = rank(this, &query, cx) else { return };
                    let search = get(this);
                    (search.query, search.matches, search.hit) = (query, matches, 0);
                    search.current()
                }
                InputEvent::PressEnter { shift, .. } => get(this).step(if *shift { -1 } else { 1 }),
                _ => return,
            };
            if let Some(ix) = hit {
                show(this, ix, window, cx);
            }
            cx.notify();
        });
        (Self { input, query: String::new(), matches: Vec::new(), hit: 0 }, subscription)
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    // The hit in view.
    pub fn current(&self) -> Option<usize> {
        self.matches.get(self.hit).copied()
    }

    fn step(&mut self, by: isize) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        self.hit = (self.hit as isize + by).rem_euclid(self.matches.len() as isize) as usize;
        self.current()
    }

    // What's typed, searched again now there's something to find; gives the hit.
    pub fn rerun(&mut self, rank: impl FnOnce(&str) -> Vec<usize>, cx: &App) -> Option<usize> {
        self.query = self.input.read(cx).value().to_string();
        (self.matches, self.hit) = (rank(&self.query), 0);
        self.current()
    }

    // The same query found again, as what it matches was renamed.
    pub fn rematch(&mut self, matches: Vec<usize>) {
        self.hit = self.hit.min(matches.len().saturating_sub(1));
        self.matches = matches;
    }

    pub fn set_placeholder(&self, text: SharedString, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.set_placeholder(text, window, cx));
    }

    // With "x of y", or `none` without a hit, inside the box so typing moves nothing.
    pub fn field(&self, none: &str, selector: &'static str, window: &Window, cx: &App) -> Input {
        let found = match (!self.query.trim().is_empty(), self.matches.len()) {
            (false, _) => None,
            (true, 0) => Some(t(cx, none)),
            (true, count) => {
                let (index, count) = ((self.hit + 1).to_string(), count.to_string());
                Some(t_with(cx, "erDiagram.matches", &[("index", &index), ("count", &count)]))
            }
        };
        let input = form::search_input(&self.input, window, cx);
        let Some(found) = found else { return input };
        let muted = cx.theme().muted_foreground;
        input.suffix(div().debug_selector(move || selector.into()).text_size(TEXT_XS).text_color(muted).child(found))
    }
}
