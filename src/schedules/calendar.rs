//! The Schedules calendar: which days it shows (a week from Monday, or the six weeks around a
//! month), and what falls on them: fires that happened, times still to come, schedules too busy
//! to draw one by one, and those with no times at all (paused or finished).
//!
//! The page draws from [`App::calendar`], which builds a [`Cal`] once and keeps it until the view,
//! the days shown, the schedules or their fires change.

use std::cell::Ref;

use chrono::{Datelike, Local, Months, NaiveDate, NaiveTime, TimeZone};

use crate::app::{App, now};
use crate::schedule::timing::Occurrences;
use crate::schedule::{Fire, Schedule, Timing};

use super::form::TimingForm;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Week,
    Month,
}

/// The days a view shows around `anchor`: the first, and how many.
pub fn span(view: View, anchor: NaiveDate) -> (NaiveDate, u32) {
    match view {
        View::Week => (monday(anchor), 7),
        View::Month => (monday(anchor.with_day(1).unwrap_or(anchor)), 42),
    }
}

/// The anchor a week or a month on (or back).
pub fn step(view: View, anchor: NaiveDate, forward: bool) -> NaiveDate {
    match (view, forward) {
        (View::Week, true) => anchor.checked_add_days(chrono::Days::new(7)),
        (View::Week, false) => anchor.checked_sub_days(chrono::Days::new(7)),
        (View::Month, true) => anchor
            .with_day(1)
            .and_then(|d| d.checked_add_months(Months::new(1))),
        (View::Month, false) => anchor
            .with_day(1)
            .and_then(|d| d.checked_sub_months(Months::new(1))),
    }
    .unwrap_or(anchor)
}

fn monday(d: NaiveDate) -> NaiveDate {
    d.checked_sub_days(chrono::Days::new(d.weekday().num_days_from_monday().into()))
        .unwrap_or(d)
}

/// When day `d` starts in `tz`: midnight, or the first hour after it a clock change skipped.
pub fn day_start<Tz: TimeZone>(d: NaiveDate, tz: &Tz) -> i64 {
    (0..3)
        .find_map(|h| {
            let t = NaiveTime::from_hms_opt(h, 0, 0)?;
            tz.from_local_datetime(&d.and_time(t)).earliest()
        })
        .map_or_else(
            || d.and_time(NaiveTime::MIN).and_utc().timestamp(),
            |t| t.timestamp(),
        )
}

/// One mark on the calendar: a fire that happened, or (with no `fire`) a time still to come.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub schedule_id: String,
    pub at: i64,
    pub fire: Option<Fire>,
}

/// What the calendar shows, and what it was built from.
#[derive(Debug)]
pub struct Cal {
    pub view: View,
    pub anchor: NaiveDate,
    pub first: NaiveDate,
    pub days: u32,
    /// Fires and times to come, by time.
    pub items: Vec<Item>,
    /// Active schedules that fire too often to draw each time.
    pub dense: Vec<String>,
    /// Schedules with no time to come: paused, or finished.
    pub idle: Vec<String>,
    schedules: Vec<Schedule>,
    fires_gen: u64,
}

impl Cal {
    /// The calendar for `view` around `anchor`. `fires` gives the fires that started in a range;
    /// times to come start at `now`.
    pub fn build<Tz: TimeZone>(
        view: View,
        anchor: NaiveDate,
        schedules: &[Schedule],
        fires: impl FnOnce(i64, i64) -> Vec<Fire>,
        now: i64,
        tz: &Tz,
    ) -> Cal {
        let (first, days) = span(view, anchor);
        let from = day_start(first, tz);
        let to = day_start(
            first
                .checked_add_days(chrono::Days::new(days.into()))
                .unwrap_or(first),
            tz,
        );
        let mut items: Vec<Item> = fires(from, to)
            .into_iter()
            .map(|f| Item {
                schedule_id: f.schedule_id.clone(),
                at: f.started_at,
                fire: Some(f),
            })
            .collect();
        let (mut dense, mut idle) = (Vec::new(), Vec::new());
        for s in schedules {
            if !s.enabled || s.next_at.is_none() {
                idle.push(s.id.clone());
                continue;
            }
            match s.timing.between(from.max(now), to, tz) {
                Occurrences::Dense => dense.push(s.id.clone()),
                Occurrences::Times(ts) => items.extend(ts.into_iter().map(|at| Item {
                    schedule_id: s.id.clone(),
                    at,
                    fire: None,
                })),
            }
        }
        items.sort_by_key(|i| i.at);
        Cal {
            view,
            anchor,
            first,
            days,
            items,
            dense,
            idle,
            schedules: schedules.to_vec(),
            fires_gen: 0,
        }
    }
}

impl App {
    /// The day the calendar is on: the one you moved to, or today.
    pub fn cal_anchor(&self) -> NaiveDate {
        self.schedule_page
            .anchor
            .unwrap_or_else(|| today(now(), &Local))
    }

    /// The calendar, built again only when something it shows has changed.
    pub fn calendar(&self) -> Ref<'_, Cal> {
        let page = &self.schedule_page;
        let anchor = self.cal_anchor();
        let fresh = page.cal.borrow().as_ref().is_some_and(|c| {
            c.view == page.view
                && c.anchor == anchor
                && c.fires_gen == page.fires_gen
                && c.schedules == self.schedules
        });
        if !fresh {
            let fires = |from, to| match &self.store {
                Some(db) => db.fires_between(from, to).unwrap_or_else(|e| {
                    eprintln!("oido: could not read fires: {e}");
                    Vec::new()
                }),
                None => Vec::new(),
            };
            let mut cal = Cal::build(page.view, anchor, &self.schedules, fires, now(), &Local);
            cal.fires_gen = page.fires_gen;
            *page.cal.borrow_mut() = Some(cal);
        }
        Ref::map(page.cal.borrow(), |c| {
            c.as_ref().unwrap_or_else(|| unreachable!())
        })
    }

    /// The next week or month, or the one before.
    pub fn cal_step(&mut self, forward: bool) {
        let anchor = step(self.schedule_page.view, self.cal_anchor(), forward);
        self.schedule_page.anchor = Some(anchor);
    }

    pub fn cal_today(&mut self) {
        self.schedule_page.anchor = None;
    }

    pub fn set_cal_view(&mut self, view: View) {
        self.schedule_page.view = view;
    }

    /// A day of the month, opened as its week.
    pub fn open_cal_day(&mut self, day: NaiveDate) {
        self.schedule_page.view = View::Week;
        self.schedule_page.anchor = Some(day);
    }

    /// A blank form that fires once, at `t`: an empty slot on the calendar, pressed.
    pub fn new_schedule_at(&mut self, t: i64) {
        self.new_schedule();
        self.schedule_page.form_mut().timing = TimingForm::of(&Timing::Once(t), &Local);
    }
}

fn today<Tz: TimeZone>(t: i64, tz: &Tz) -> NaiveDate {
    tz.timestamp_opt(t, 0)
        .earliest()
        .map_or_else(NaiveDate::default, |d| d.date_naive())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::FixedOffset;

    use super::*;
    use crate::schedule::{FireStatus, Target};

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn a_week_starts_on_monday_and_a_month_shows_six_weeks_from_one() {
        // Saturday 12 Dec 2026 and Monday 7 Dec are both in the week of Monday 7 Dec.
        assert_eq!(span(View::Week, date(2026, 12, 12)), (date(2026, 12, 7), 7));
        assert_eq!(span(View::Week, date(2026, 12, 7)), (date(2026, 12, 7), 7));
        // 1 Dec 2026 is a Tuesday; 1 Feb 2026 a Sunday.
        assert_eq!(
            span(View::Month, date(2026, 12, 12)),
            (date(2026, 11, 30), 42)
        );
        assert_eq!(span(View::Month, date(2026, 2, 1)), (date(2026, 1, 26), 42));
    }

    #[test]
    fn stepping_moves_a_week_or_to_the_next_month_whatever_its_length() {
        assert_eq!(
            step(View::Week, date(2026, 12, 12), true),
            date(2026, 12, 19)
        );
        assert_eq!(
            step(View::Week, date(2026, 1, 3), false),
            date(2025, 12, 27)
        );
        assert_eq!(step(View::Month, date(2026, 1, 31), true), date(2026, 2, 1));
        assert_eq!(
            step(View::Month, date(2026, 3, 15), false),
            date(2026, 2, 1)
        );
    }

    #[test]
    fn the_calendar_holds_past_fires_times_to_come_busy_and_idle_schedules() {
        let tz = FixedOffset::east_opt(2 * 3600).unwrap();
        let at = |d: u32, h: u32| {
            tz.with_ymd_and_hms(2026, 12, d, h, 0, 0)
                .unwrap()
                .timestamp()
        };
        // Wednesday 9 Dec, noon.
        let now = at(9, 12);
        let make = |name: &str, timing| {
            let target = Target::Prompt("hi".into());
            Schedule::new("a1", name, target, timing, now, &tz).unwrap()
        };
        let daily = make("daily", Timing::cron("0 9 * * *").unwrap());
        let busy = make("busy", Timing::every(now, 300).unwrap());
        let mut paused = make("paused", Timing::cron("0 9 * * *").unwrap());
        paused.enabled = false;
        let mut done = make("done", Timing::Once(at(10, 9)));
        done.next_at = None; // fired already
        let fire = Fire {
            id: "f1".into(),
            schedule_id: daily.id.clone(),
            due_at: at(8, 9),
            started_at: at(8, 9),
            finished_at: Some(at(8, 9)),
            status: FireStatus::Succeeded,
            note: String::new(),
            session_id: Some("chat".into()),
            workflow_run_id: None,
        };
        let schedules = [daily.clone(), busy.clone(), paused.clone(), done.clone()];
        let mut asked = None;
        let cal = Cal::build(
            View::Week,
            date(2026, 12, 9),
            &schedules,
            |from, to| {
                asked = Some((from, to));
                vec![fire.clone()]
            },
            now,
            &tz,
        );
        // Fires are asked for over the whole week, Monday 7 to Monday 14, local midnight.
        assert_eq!(asked, Some((at(7, 0), at(14, 0))));
        assert_eq!((cal.first, cal.days), (date(2026, 12, 7), 7));
        let planned: Vec<i64> = cal
            .items
            .iter()
            .filter(|i| i.fire.is_none())
            .map(|i| i.at)
            .collect();
        // Wednesday's 09:00 has passed: Thursday to Sunday are still to come.
        assert_eq!(planned, (10..=13).map(|d| at(d, 9)).collect::<Vec<_>>());
        assert_eq!(
            cal.items[0].fire.as_ref(),
            Some(&fire),
            "the past fire, first"
        );
        assert_eq!(cal.dense, [busy.id]);
        assert_eq!(cal.idle, [paused.id, done.id]);
    }

    #[test]
    fn the_app_reads_fires_again_only_when_they_change_and_slots_open_a_once_form() {
        let db = crate::testing::TempDb::new();
        let mut app = db.open_with_samples();
        let agent = app.current().unwrap().id.clone();
        let t = now();
        let target = Target::Prompt("hi".into());
        let s = Schedule::new(
            &agent,
            "Daily",
            target,
            Timing::cron("0 9 * * *").unwrap(),
            t,
            &Local,
        )
        .unwrap();
        app.save("s", |db| db.put_schedule(&s));
        app.schedules.push(s.clone());
        let past = |app: &App| {
            app.calendar()
                .items
                .iter()
                .filter(|i| i.fire.is_some())
                .count()
        };
        assert_eq!(past(&app), 0);

        // A fire saved the way the runner saves one shows at once.
        let fire = Fire {
            id: "f1".into(),
            schedule_id: s.id.clone(),
            due_at: t,
            started_at: t,
            finished_at: None,
            status: FireStatus::Running,
            note: String::new(),
            session_id: None,
            workflow_run_id: None,
        };
        app.save_fire(|db| db.insert_fire(&fire));
        assert_eq!(past(&app), 1);

        let today = app.cal_anchor();
        app.cal_step(true);
        assert_eq!(app.cal_anchor(), step(View::Week, today, true));
        app.set_cal_view(View::Month);
        assert_eq!(app.calendar().view, View::Month);
        app.cal_today();
        assert_eq!(app.cal_anchor(), today);
        app.open_cal_day(date(2027, 1, 20));
        assert_eq!(
            (app.schedule_page.view, app.cal_anchor()),
            (View::Week, date(2027, 1, 20))
        );

        let at = Local
            .with_ymd_and_hms(2027, 1, 20, 14, 0, 0)
            .unwrap()
            .timestamp();
        app.new_schedule_at(at);
        let timing = &app.schedule_page.form.as_ref().unwrap().timing;
        assert_eq!(timing.when, super::super::form::When::Once);
        assert_eq!(timing.once.text, "2027-01-20 14:00");
    }
}
