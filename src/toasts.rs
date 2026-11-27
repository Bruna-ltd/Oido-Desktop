//! Toasts: short notices that pop up in the window's bottom-right corner (docs/toasts.md).
//!
//! [`Toasts`] keeps them in order, the first [`ON_SCREEN`] showing and the rest waiting, and
//! counts each one's time down only while you can see it: on screen, the pointer not over it,
//! the window in focus. Drawing them is `ui::toasts`.
#![allow(
    dead_code,
    reason = "the first callers come with phase 2 (docs/toasts.md)"
)]

use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::app::App;

/// How many show at once; more wait in line.
pub const ON_SCREEN: usize = 3;
/// How long an info or success toast stays.
const SHORT: Duration = Duration::from_secs(4);
/// How long one with buttons stays, so there is time to press one.
const WITH_ACTIONS: Duration = Duration::from_secs(6);
/// How often the countdown bar moves while a toast's time runs.
const BAR_STEP: Duration = Duration::from_millis(100);
/// How soon after one an agent's chat or task may show another.
pub const SPACING: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Info,
    Success,
    Warning,
    Error,
}

/// How long a toast stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Life {
    For(Duration),
    /// Until it is closed.
    Stays,
}

/// A button on a toast: pressing it runs `run`, then closes the toast.
#[derive(Clone)]
pub struct Action {
    pub label: String,
    pub run: Rc<dyn Fn(&mut App)>,
}

/// One toast to show, built as `Toast::success("Saved").key("save")`.
#[derive(Clone)]
pub struct Toast {
    pub key: Option<String>,
    pub kind: Kind,
    pub title: String,
    pub body: Option<String>,
    pub actions: Vec<Action>,
    /// The chat a click on the toast opens.
    pub chat: Option<String>,
    life: Option<Life>,
}

impl Toast {
    pub fn new(kind: Kind, title: impl Into<String>) -> Toast {
        Toast {
            key: None,
            kind,
            title: title.into(),
            body: None,
            actions: Vec::new(),
            chat: None,
            life: None,
        }
    }
    pub fn info(title: impl Into<String>) -> Toast {
        Toast::new(Kind::Info, title)
    }
    pub fn success(title: impl Into<String>) -> Toast {
        Toast::new(Kind::Success, title)
    }
    pub fn warning(title: impl Into<String>) -> Toast {
        Toast::new(Kind::Warning, title)
    }
    pub fn error(title: impl Into<String>) -> Toast {
        Toast::new(Kind::Error, title)
    }
    /// Showing another toast with this key replaces this one instead of adding one.
    pub fn key(mut self, key: impl Into<String>) -> Toast {
        self.key = Some(key.into());
        self
    }
    /// The line under the title.
    pub fn body(mut self, body: impl Into<String>) -> Toast {
        self.body = Some(body.into());
        self
    }
    pub fn action(mut self, label: impl Into<String>, run: impl Fn(&mut App) + 'static) -> Toast {
        self.actions.push(Action {
            label: label.into(),
            run: Rc::new(run),
        });
        self
    }
    /// A click on it opens chat `sid`.
    pub fn opens(mut self, sid: impl Into<String>) -> Toast {
        self.chat = Some(sid.into());
        self
    }
    /// Stays `d` on screen, whatever its kind.
    pub fn lasts(mut self, d: Duration) -> Toast {
        self.life = Some(Life::For(d));
        self
    }
    /// Stays until closed, whatever its kind.
    pub fn stays(mut self) -> Toast {
        self.life = Some(Life::Stays);
        self
    }
    /// What it was given, else its kind's: info and success hide, warnings and errors stay.
    pub fn life(&self) -> Life {
        self.life.unwrap_or(match self.kind {
            Kind::Info | Kind::Success if self.actions.is_empty() => Life::For(SHORT),
            Kind::Info | Kind::Success => Life::For(WITH_ACTIONS),
            Kind::Warning | Kind::Error => Life::Stays,
        })
    }
}

/// A toast in the line, with its time.
pub struct Shown {
    pub id: u64,
    pub toast: Toast,
    /// Its whole time and what is left of it as of `since` (or now, when it is not running);
    /// none for one that stays.
    total: Option<Duration>,
    left: Option<Duration>,
    /// When its time last started running; none while it is paused.
    since: Option<Instant>,
    hovered: bool,
}

impl Shown {
    fn left_at(&self, now: Instant) -> Option<Duration> {
        let left = self.left?;
        Some(match self.since {
            Some(t) => left.saturating_sub(now.saturating_duration_since(t)),
            None => left,
        })
    }
}

/// The toasts, in the order they show: the first [`ON_SCREEN`] are on screen.
#[derive(Default)]
pub struct Toasts {
    list: Vec<Shown>,
    next: u64,
    /// Whether the window is in focus, so time runs.
    watched: bool,
    /// When each source last showed one, for [`Toasts::show_from`]; none older than [`SPACING`].
    raised: std::collections::HashMap<String, Instant>,
}

impl Toasts {
    /// The toasts on screen, oldest first.
    pub fn on_screen(&self) -> &[Shown] {
        &self.list[..self.list.len().min(ON_SCREEN)]
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// How much of `id`'s time is left, from 1 down to 0; none for one that stays.
    pub fn left_fraction(&self, id: u64, now: Instant) -> Option<f32> {
        let s = self.list.iter().find(|s| s.id == id)?;
        let total = s.total?.as_secs_f32();
        Some(if total > 0.0 {
            (s.left_at(now)?.as_secs_f32() / total).clamp(0.0, 1.0)
        } else {
            0.0
        })
    }

    /// Shows `toast`: in the place of the one with its key, its time started again, else last
    /// in line.
    pub fn show(&mut self, toast: Toast, now: Instant) {
        self.settle(now);
        let total = match toast.life() {
            Life::For(d) => Some(d),
            Life::Stays => None,
        };
        let same = toast.key.as_ref().and_then(|k| {
            self.list
                .iter_mut()
                .find(|s| s.toast.key.as_ref() == Some(k))
        });
        match same {
            Some(s) => {
                s.toast = toast;
                s.total = total;
                s.left = total;
                s.since = None;
            }
            None => {
                self.next += 1;
                self.list.push(Shown {
                    id: self.next,
                    toast,
                    total,
                    left: total,
                    since: None,
                    hovered: false,
                });
            }
        }
        self.settle(now);
    }

    /// [`Toasts::show`] for `source` (an agent's chat or task), at most once each [`SPACING`].
    /// False when it came too soon and was dropped.
    pub fn show_from(&mut self, source: &str, toast: Toast, now: Instant) -> bool {
        self.raised
            .retain(|_, at| now.saturating_duration_since(*at) < SPACING);
        if self.raised.contains_key(source) {
            return false;
        }
        self.raised.insert(source.to_owned(), now);
        self.show(toast, now);
        true
    }

    /// Closes `id`; the next in line shows.
    pub fn close(&mut self, id: u64, now: Instant) {
        self.settle(now);
        self.list.retain(|s| s.id != id);
        self.settle(now);
    }

    /// Closes the toast with `key`, if there is one.
    pub fn close_key(&mut self, key: &str, now: Instant) {
        if let Some(id) = self
            .list
            .iter()
            .find(|s| s.toast.key.as_deref() == Some(key))
            .map(|s| s.id)
        {
            self.close(id, now);
        }
    }

    /// Closes the newest toast on screen; false when none shows.
    pub fn close_newest(&mut self, now: Instant) -> bool {
        let Some(id) = self.on_screen().last().map(|s| s.id) else {
            return false;
        };
        self.close(id, now);
        true
    }

    /// The pointer went over `id` (or left it): its time stops while it is there.
    pub fn hover(&mut self, id: u64, inside: bool, now: Instant) {
        self.settle(now);
        if let Some(s) = self.list.iter_mut().find(|s| s.id == id) {
            s.hovered = inside;
        }
        self.settle(now);
    }

    /// The window came into focus or went out of it: time only runs while it is in focus.
    pub fn watch(&mut self, watched: bool, now: Instant) {
        self.settle(now);
        self.watched = watched;
        self.settle(now);
    }

    /// Closes the toasts whose time is up. Returns whether anything changed on screen (a toast
    /// closed, or a countdown moved) and when to look again, if a toast's time runs.
    pub fn tick(&mut self, now: Instant) -> (bool, Option<Duration>) {
        self.settle(now);
        let before = self.list.len();
        self.list.retain(|s| s.left != Some(Duration::ZERO));
        let closed = self.list.len() != before;
        self.settle(now);
        let next = self
            .on_screen()
            .iter()
            .filter(|s| s.since.is_some())
            .filter_map(|s| s.left)
            .min()
            .map(|left| left.min(BAR_STEP));
        (closed || next.is_some(), next)
    }

    /// Brings every toast's time up to `now`, and starts or stops it as it is now seen or not.
    fn settle(&mut self, now: Instant) {
        let watched = self.watched;
        for (i, s) in self.list.iter_mut().enumerate() {
            s.left = s.left_at(now);
            let runs = watched && i < ON_SCREEN && !s.hovered && s.left.is_some();
            s.since = runs.then_some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn watched(t0: Instant) -> Toasts {
        let mut t = Toasts::default();
        t.watch(true, t0);
        t
    }

    fn titles(t: &Toasts) -> Vec<&str> {
        t.list.iter().map(|s| s.toast.title.as_str()).collect()
    }

    #[test]
    fn each_kind_stays_its_own_time_unless_told() {
        assert_eq!(Toast::info("a").life(), Life::For(SHORT));
        assert_eq!(Toast::success("a").life(), Life::For(SHORT));
        assert_eq!(Toast::warning("a").life(), Life::Stays);
        assert_eq!(Toast::error("a").life(), Life::Stays);
        assert_eq!(
            Toast::info("a").action("Undo", |_| {}).life(),
            Life::For(WITH_ACTIONS)
        );
        assert_eq!(Toast::error("a").lasts(secs(2)).life(), Life::For(secs(2)));
        assert_eq!(Toast::success("a").stays().life(), Life::Stays);
    }

    #[test]
    fn a_toast_closes_when_its_time_is_up_and_one_that_stays_does_not() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("short"), t0);
        t.show(Toast::error("stays"), t0);
        assert!(t.tick(t0 + secs(3)).0, "the countdown moves");
        assert_eq!(titles(&t), ["short", "stays"]);
        t.tick(t0 + secs(4));
        assert_eq!(titles(&t), ["stays"]);
        assert_eq!(
            t.tick(t0 + secs(60)),
            (false, None),
            "nothing runs: no frames asked for"
        );
        assert_eq!(titles(&t), ["stays"]);
    }

    #[test]
    fn time_stops_while_the_pointer_is_over_it() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("a"), t0);
        let id = t.list[0].id;
        t.hover(id, true, t0 + secs(1));
        t.tick(t0 + secs(30));
        assert_eq!(titles(&t), ["a"], "paused under the pointer");
        t.hover(id, false, t0 + secs(30));
        t.tick(t0 + secs(32));
        assert_eq!(titles(&t), ["a"], "3 s were left when the pointer came");
        t.tick(t0 + secs(33));
        assert!(t.is_empty());
    }

    #[test]
    fn time_stops_while_the_window_is_out_of_focus() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("a"), t0);
        t.watch(false, t0 + secs(2));
        t.tick(t0 + secs(100));
        assert_eq!(titles(&t), ["a"]);
        t.watch(true, t0 + secs(100));
        assert_eq!(t.left_fraction(t.list[0].id, t0 + secs(101)), Some(0.25));
        t.tick(t0 + secs(102));
        assert!(t.is_empty());
    }

    #[test]
    fn extras_wait_in_line_and_their_time_starts_when_they_show() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        for n in ["1", "2", "3"] {
            t.show(Toast::error(n), t0);
        }
        t.show(Toast::info("4"), t0);
        assert_eq!(t.on_screen().len(), ON_SCREEN);
        t.tick(t0 + secs(10));
        assert_eq!(
            titles(&t),
            ["1", "2", "3", "4"],
            "4 waited; its time did not run"
        );
        let first = t.list[0].id;
        t.close(first, t0 + secs(10));
        t.tick(t0 + secs(13));
        assert_eq!(titles(&t), ["2", "3", "4"]);
        t.tick(t0 + secs(14));
        assert_eq!(titles(&t), ["2", "3"]);
    }

    #[test]
    fn the_same_key_replaces_in_place_and_starts_again() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("Saving…").key("save").stays(), t0);
        t.show(Toast::info("other"), t0);
        t.show(Toast::success("Saved").key("save"), t0 + secs(3));
        assert_eq!(titles(&t), ["Saved", "other"], "kept its place");
        t.tick(t0 + secs(4));
        assert_eq!(titles(&t), ["Saved"], "other ran out; Saved started at 3 s");
        t.tick(t0 + secs(7));
        assert!(t.is_empty());
    }

    #[test]
    fn a_source_shows_one_each_spacing() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        assert!(t.show_from("chat", Toast::info("a"), t0));
        assert!(!t.show_from("chat", Toast::info("b"), t0 + secs(4)));
        assert!(t.show_from("other", Toast::info("c"), t0 + secs(4)));
        assert!(t.show_from("chat", Toast::info("d"), t0 + SPACING));
        assert_eq!(titles(&t), ["a", "c", "d"]);
    }

    #[test]
    fn toasts_without_a_key_always_add() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("Saved"), t0);
        t.show(Toast::info("Saved"), t0);
        assert_eq!(t.list.len(), 2);
    }

    #[test]
    fn closing_by_key_and_the_newest() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        assert!(!t.close_newest(t0));
        t.show(Toast::error("a").key("a"), t0);
        t.show(Toast::error("b"), t0);
        t.show(Toast::error("c"), t0);
        t.show(Toast::error("d"), t0);
        assert!(t.close_newest(t0));
        assert_eq!(
            titles(&t),
            ["a", "b", "d"],
            "the newest on screen, not the waiting one"
        );
        t.close_key("a", t0);
        t.close_key("missing", t0);
        assert_eq!(titles(&t), ["b", "d"]);
    }

    #[test]
    fn it_looks_again_by_the_bar_step_or_sooner() {
        let t0 = Instant::now();
        let mut t = watched(t0);
        t.show(Toast::info("a").lasts(Duration::from_millis(50)), t0);
        assert_eq!(t.tick(t0).1, Some(Duration::from_millis(50)));
        let mut u = watched(t0);
        u.show(Toast::info("b"), t0);
        assert_eq!(u.tick(t0).1, Some(BAR_STEP));
    }
}
