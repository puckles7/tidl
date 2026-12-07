//! Event layout algorithms — all-day banner placement and timed-event overlap.

use super::date_helpers::{
    days_in_month, event_minutes_on_day, parse_dt, weekday_of_first, ymd_to_jdn,
};
use crate::api::Event;

pub struct AllDaySlot {
    pub row: usize,
    pub left_col: f64,
    pub right_col: f64,
    pub clips_left: bool,
    pub clips_right: bool,
}

/// For each event in the all-day banner (all-day events and multi-day timed
/// events, pre-filtered to those touching the visible week), return an
/// [`AllDaySlot`] describing which row and horizontal extent to render.
pub fn compute_allday_layout(events: &[Event], week_days: &[(i32, u32, u32)]) -> Vec<AllDaySlot> {
    let n = week_days.len();
    if n == 0 || events.is_empty() {
        return vec![];
    }

    let day_s = |&(y, m, d): &(i32, u32, u32)| -> String { format!("{:04}-{:02}-{:02}", y, m, d) };
    let first_str = day_s(&week_days[0]);
    let last_str = day_s(&week_days[n - 1]);

    let spans: Vec<(f64, f64, bool, bool)> = events
        .iter()
        .map(|e| {
            let ev_start_date = &e.start[..10.min(e.start.len())];
            let ev_end_date = &e.end[..10.min(e.end.len())];

            let clips_left = ev_start_date < first_str.as_str();
            let clips_right = ev_end_date > last_str.as_str();

            let start_frac: f64 = if e.all_day {
                0.0
            } else {
                parse_dt(&e.start)
                    .map(|(_, _, _, h, m)| (h * 60 + m) as f64 / 1440.0)
                    .unwrap_or(0.0)
            };
            let end_frac: f64 = if e.all_day {
                1.0
            } else {
                parse_dt(&e.end)
                    .map(|(_, _, _, h, m)| (h * 60 + m) as f64 / 1440.0)
                    .unwrap_or(1.0)
            };

            let start_col_idx: f64 = if clips_left {
                0.0
            } else {
                week_days
                    .iter()
                    .position(|d| day_s(d) == ev_start_date)
                    .map(|i| i as f64 + start_frac)
                    .unwrap_or(0.0)
            };
            let end_col_idx: f64 = if clips_right {
                n as f64
            } else if e.all_day {
                week_days
                    .iter()
                    .position(|d| day_s(d) == ev_end_date)
                    .map(|i| i as f64 + 1.0)
                    .unwrap_or(n as f64)
            } else {
                week_days
                    .iter()
                    .position(|d| day_s(d) == ev_end_date)
                    .map(|i| i as f64 + end_frac)
                    .unwrap_or(n as f64)
            };

            (start_col_idx, end_col_idx, clips_left, clips_right)
        })
        .collect();

    let mut rows: Vec<usize> = vec![0; events.len()];
    let mut row_right: Vec<f64> = Vec::new();
    let mut order: Vec<usize> = (0..events.len()).collect();
    order.sort_by(|&a, &b| {
        spans[a]
            .0
            .partial_cmp(&spans[b].0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                spans[a]
                    .1
                    .partial_cmp(&spans[b].1)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });

    for &i in &order {
        let (lc, rc, _, _) = spans[i];
        let row = row_right
            .iter()
            .position(|&end| end <= lc)
            .unwrap_or_else(|| {
                row_right.push(-1.0);
                row_right.len() - 1
            });
        rows[i] = row;
        row_right[row] = rc;
    }

    spans
        .into_iter()
        .zip(rows)
        .map(|((lc, rc, cl, cr), row)| AllDaySlot {
            row,
            left_col: lc,
            right_col: rc,
            clips_left: cl,
            clips_right: cr,
        })
        .collect()
}

/// Minimum vertical separation (px) between the tops of two overlapping events
/// for the later one to be drawn *nested* (indented over the earlier) instead
/// of side by side. Roughly one title line plus the block's padding: when a
/// later block starts inside the earlier block's title band, indenting it would
/// paint over that title, so the two must split the width instead.
///
/// This is deliberately a *fixed* one-line height rather than a measured value.
/// Measuring each card's rendered text and feeding it back into the grouping
/// made the layout feed on itself: once a card became narrow enough for its
/// time to wrap, the taller measured band pulled more events into the same
/// side-by-side group, which made every card narrower still. A staggered stack
/// then ratcheted into a wall of ~14px slivers and never recovered (even after
/// the overlap that caused it was removed) until a full reload. A one-line
/// band keeps the grouping independent of the rendered width.
const TITLE_BAND_PX: f64 = 20.0;
/// Preferred horizontal indent (percent of the day column) added per nesting
/// level.
const INDENT_STEP_PCT: f64 = 6.0;
/// Never shrink a nesting level below this share of the column width; the
/// indent step is reduced for very deep stacks to honour it.
const MIN_LEVEL_WIDTH_PCT: f64 = 35.0;

/// For each timed event in `events` (already filtered to those touching the
/// day), return `(left_pct, width_pct)` — the horizontal slot within the
/// column.
///
/// Modelled on the iPhone calendar: events that start at (nearly) the same time
/// share the width side by side, but an event that starts far enough below an
/// already-running one is *nested* — right-aligned, with a small left indent so
/// the event underneath stays visible in its own colour. This keeps titles
/// readable instead of dividing the column into ever-narrower strips: a stack of
/// `N` staggered events now loses only `N * INDENT_STEP_PCT` width in total
/// rather than shrinking every card to `100 / N` percent.
///
/// `px_per_hour` is the current grid scale (CSS `--hour-h`). It is used only to
/// turn the fixed pixel height of a title line into a start-time threshold, so
/// the "same time → side by side" rule holds at every zoom level.
///
/// Each event is clipped to the portion visible on `day` (see
/// [`event_minutes_on_day`]), so a timed event running past midnight is placed
/// in every day column it crosses instead of vanishing from the time grid.
pub fn compute_layout_for_day(
    events: &[Event],
    day: (i32, u32, u32),
    px_per_hour: f64,
) -> Vec<(f64, f64)> {
    let spans: Vec<(i32, i32)> = events
        .iter()
        .map(|e| {
            event_minutes_on_day(&e.start, &e.end, day).unwrap_or_else(|| event_minutes_default(e))
        })
        .collect();
    compute_layout_spans(&spans, px_per_hour)
}

/// Whole-event `(start_minute, end_minute)` span for a same-day timed event.
fn event_minutes_default(e: &Event) -> (i32, i32) {
    let (_, _, _, sh, sm) = parse_dt(&e.start).unwrap_or((0, 0, 0, 0, 0));
    let (_, _, _, eh, em) = parse_dt(&e.end).unwrap_or((0, 0, 0, 1, 0));
    let start = sh as i32 * 60 + sm as i32;
    let end = (eh as i32 * 60 + em as i32).max(start + 15);
    (start, end)
}

fn compute_layout_spans(spans: &[(i32, i32)], px_per_hour: f64) -> Vec<(f64, f64)> {
    let n = spans.len();
    if n == 0 {
        return vec![];
    }

    let s_m = |i: usize| -> i32 { spans[i].0 };
    let e_m = |i: usize| -> i32 { spans[i].1 };

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        s_m(a)
            .cmp(&s_m(b))
            .then(e_m(a).cmp(&e_m(b)))
            .then(a.cmp(&b))
    });

    // Group events that share the horizontal band: side by side only when they
    // start at (nearly) the same time. Membership is measured against the
    // group's *earliest* start, not the most recently added event's. Comparing
    // against the last start let a chain of events spaced just under the band
    // ("9:00, 9:15, 9:30, …") keep pulling one another into a single group;
    // each join narrowed every member until the column was a wall of slivers.
    // Against the first start the same chain anchors at 9:00, so 9:30 starts a
    // new (nested) group and only a genuine same-start cluster shares width.
    struct Group {
        members: Vec<usize>,
        first_start: i32,
        max_end: i32,
    }
    let mut groups: Vec<Group> = Vec::new();
    for &i in &order {
        let start = s_m(i);
        let end = e_m(i);
        if let Some(g) = groups.last_mut() {
            let gap_px = (start - g.first_start) as f64 / 60.0 * px_per_hour.max(0.0);
            // Still overlapping something underneath (so there is a block to
            // nest over) *and* starting within one title line of the group's
            // first member (so a nested block would paint over that title).
            if g.max_end > start && gap_px < TITLE_BAND_PX {
                g.members.push(i);
                g.max_end = g.max_end.max(end);
                continue;
            }
        }
        groups.push(Group {
            members: vec![i],
            first_start: start,
            max_end: end,
        });
    }

    // Each group nests one level deeper than the deepest group still on screen
    // when it starts; groups separated in time reuse the same level (full
    // width again once everything above them has ended).
    let mut levels: Vec<usize> = vec![0; groups.len()];
    for gi in 0..groups.len() {
        let start = s_m(groups[gi].members[0]);
        let mut deepest: Option<usize> = None;
        for pj in 0..gi {
            if groups[pj].max_end > start {
                deepest = Some(deepest.map_or(levels[pj], |d| d.max(levels[pj])));
            }
        }
        levels[gi] = deepest.map_or(0, |d| d + 1);
    }

    let max_level = levels.iter().copied().max().unwrap_or(0);
    let indent = if max_level == 0 {
        0.0
    } else {
        INDENT_STEP_PCT.min((100.0 - MIN_LEVEL_WIDTH_PCT) / max_level as f64)
    };

    let mut result = vec![(0.0, 100.0); n];
    for (gi, g) in groups.iter().enumerate() {
        let offset = levels[gi] as f64 * indent;
        let available = (100.0 - offset).max(0.0);
        let width = available / g.members.len() as f64;
        for (j, &i) in g.members.iter().enumerate() {
            result[i] = (offset + j as f64 * width, width);
        }
    }
    result
}

/// Per-day render info for the month mini-calendar's event-line indicator.
#[derive(Clone, Debug, PartialEq)]
pub struct MonthDayMark {
    pub color: String,
    /// False for a single-day event — rendered as a short centered pill,
    /// never merged with a neighboring day's mark even if adjacent.
    pub multiday: bool,
    /// True: this day's bar should merge with the day to its left (same
    /// event continues from there) — straight edge, no rounding.
    pub join_left: bool,
    pub join_right: bool,
    /// True: this day is the event's real start/end date (not just where
    /// the visible month or grid row happens to cut it off) — chamfered edge.
    pub bevel_left: bool,
    pub bevel_right: bool,
}

#[derive(Clone)]
struct DaySpan {
    color: String,
    start_jdn: i32,
    end_jdn: i32,
}

/// For each day of `year`-`month`, the render info for the first event
/// covering that day (`None` = no event). Index 0 is unused padding so
/// callers can index directly by day-of-month (1..=num_days).
///
/// Two adjacent days only merge into one continuous bar when they're
/// covered by the *same* event span (same start/end date) — this is what
/// distinguishes a real multi-day event from two different single-day (or
/// multi-day) events that simply happen to fall on neighboring days.
pub fn compute_month_day_marks(
    events: &[Event],
    year: i32,
    month: u32,
) -> Vec<Option<MonthDayMark>> {
    let first_dow = weekday_of_first(year, month) as usize;
    let num_days = days_in_month(year, month);
    let month_start_jdn = ymd_to_jdn(year, month, 1);
    let month_end_jdn = ymd_to_jdn(year, month, num_days);

    let mut day_span: Vec<Option<DaySpan>> = vec![None; num_days as usize + 2];

    // Multi-day all-day events are laid down first so a long-running span
    // always wins a day's color/continuity — a single-day event (all-day or
    // timed) landing in the middle of it shouldn't break up the bar — then
    // single-day all-day events, then timed events fill in whatever's left.
    struct Candidate<'a> {
        event: &'a Event,
        start_jdn: i32,
        end_jdn: i32,
    }
    let mut candidates: Vec<Candidate> = events
        .iter()
        .filter_map(|e| {
            let s = e.start.trim();
            let t = e.end.trim();
            if s.len() < 10 || t.len() < 10 {
                return None;
            }
            let (Ok(sy), Ok(sm), Ok(sd)): (Result<i32, _>, Result<u32, _>, Result<u32, _>) =
                (s[0..4].parse(), s[5..7].parse(), s[8..10].parse())
            else {
                return None;
            };
            let (Ok(ey), Ok(em), Ok(ed)): (Result<i32, _>, Result<u32, _>, Result<u32, _>) =
                (t[0..4].parse(), t[5..7].parse(), t[8..10].parse())
            else {
                return None;
            };
            Some(Candidate {
                event: e,
                start_jdn: ymd_to_jdn(sy, sm, sd),
                end_jdn: ymd_to_jdn(ey, em, ed),
            })
        })
        .collect();

    // Category first (multi-day all-day > single-day all-day > timed), then
    // within a category the longer-running event wins — so e.g. two
    // overlapping multi-day all-day events don't hand a continuous bar off
    // mid-week to whichever is shorter, breaking the longer one's join.
    let priority = |c: &Candidate| -> (u8, i32) {
        let category = match (c.event.all_day, c.end_jdn > c.start_jdn) {
            (true, true) => 0,  // multi-day all-day
            (true, false) => 1, // single-day all-day
            (false, _) => 2,    // timed
        };
        (category, c.start_jdn - c.end_jdn) // negative duration: longest first
    };
    candidates.sort_by_key(priority);

    for c in &candidates {
        let first_jdn = c.start_jdn.max(month_start_jdn);
        let last_jdn = c.end_jdn.min(month_end_jdn);
        if first_jdn > last_jdn {
            continue;
        }

        let first_d = (first_jdn - month_start_jdn + 1) as usize;
        let last_d = (last_jdn - month_start_jdn + 1) as usize;
        let color = c
            .event
            .calendar_color
            .clone()
            .unwrap_or_else(|| "var(--primary-color)".to_string());

        for slot in day_span.iter_mut().take(last_d + 1).skip(first_d) {
            if slot.is_none() {
                *slot = Some(DaySpan {
                    color: color.clone(),
                    start_jdn: c.start_jdn,
                    end_jdn: c.end_jdn,
                });
            }
        }
    }

    let same_span = |a: &DaySpan, b: &Option<DaySpan>| -> bool {
        b.as_ref()
            .is_some_and(|b| b.start_jdn == a.start_jdn && b.end_jdn == a.end_jdn)
    };

    let mut marks: Vec<Option<MonthDayMark>> = vec![None; num_days as usize + 1];
    for d in 1..=num_days as usize {
        let Some(span) = &day_span[d] else { continue };
        let multiday = span.end_jdn > span.start_jdn;
        let day_jdn = month_start_jdn + d as i32 - 1;
        let row = (first_dow + d - 1) / 7;

        let left_in_row = d > 1 && (first_dow + d - 2) / 7 == row;
        let right_in_row = d < num_days as usize && (first_dow + d) / 7 == row;

        let join_left = multiday && left_in_row && same_span(span, &day_span[d - 1]);
        let join_right = multiday && right_in_row && same_span(span, &day_span[d + 1]);

        let bevel_left = multiday && !join_left && day_jdn == span.start_jdn;
        let bevel_right = multiday && !join_right && day_jdn == span.end_jdn;

        marks[d] = Some(MonthDayMark {
            color: span.color.clone(),
            multiday,
            join_left,
            join_right,
            bevel_left,
            bevel_right,
        });
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::super::date_helpers::add_days;
    use super::*;

    fn make_event(start: &str, end: &str, all_day: bool) -> Event {
        Event {
            id: "uid1".into(),
            summary: "Test".into(),
            start: start.into(),
            end: end.into(),
            all_day,
            description: None,
            priority: None,
            alarms: vec![],
            calendar: "personal".into(),
            calendar_color: None,
            rrule: None,
            occurrence_start: None,
            is_exception: false,
            start_epoch_ms: 0,
            owner_username: String::new(),
            shared_permission: None,
        }
    }

    fn week_mon() -> Vec<(i32, u32, u32)> {
        (0..7i32).map(|i| add_days(2025, 4, 14, i)).collect()
    }

    #[test]
    fn timed_multiday_start_frac_noon() {
        let ev = make_event("2025-04-15 12:00", "2025-04-17 18:00", false);
        let days = week_mon();
        let slots = compute_allday_layout(&[ev], &days);
        assert_eq!(slots.len(), 1);
        let s = &slots[0];
        assert!(
            (s.left_col - 1.5).abs() < 1e-9,
            "expected left_col=1.5, got {}",
            s.left_col
        );
        assert!(
            (s.right_col - 3.75).abs() < 1e-9,
            "expected right_col=3.75, got {}",
            s.right_col
        );
        assert!(!s.clips_left);
        assert!(!s.clips_right);
    }

    #[test]
    fn timed_multiday_start_frac_midnight() {
        let ev = make_event("2025-04-14 00:00", "2025-04-16 06:00", false);
        let days = week_mon();
        let slots = compute_allday_layout(&[ev], &days);
        assert_eq!(slots.len(), 1);
        let s = &slots[0];
        assert!(
            (s.left_col - 0.0).abs() < 1e-9,
            "expected left_col=0.0 (midnight Mon), got {}",
            s.left_col
        );
    }

    #[test]
    fn timed_multiday_clips_left() {
        let ev = make_event("2025-04-10 12:00", "2025-04-15 18:00", false);
        let days = week_mon();
        let slots = compute_allday_layout(&[ev], &days);
        assert_eq!(slots.len(), 1);
        let s = &slots[0];
        assert!(s.clips_left, "should clip left");
        assert!((s.left_col - 0.0).abs() < 1e-9);
    }

    // ── compute_month_day_marks ─────────────────────────────────────────────
    // All cases use April 2025 (2025-04-01 is a Tuesday, so weekday_of_first
    // is 1 and days 14-20 fall in one grid row, day 21 starts the next row —
    // matches week_mon()'s assumption that 2025-04-14 is a Monday).

    #[test]
    fn single_day_event_is_not_multiday() {
        let ev = make_event("2025-04-15", "2025-04-15", true);
        let marks = compute_month_day_marks(&[ev], 2025, 4);

        let m15 = marks[15].as_ref().expect("day 15 should have a mark");
        assert!(!m15.multiday);
        assert!(!m15.join_left && !m15.join_right);
        assert!(!m15.bevel_left && !m15.bevel_right);
        assert!(marks[14].is_none());
        assert!(marks[16].is_none());
    }

    #[test]
    fn two_adjacent_single_day_events_do_not_merge() {
        let a = make_event("2025-04-14", "2025-04-14", true);
        let b = make_event("2025-04-15", "2025-04-15", true);
        let marks = compute_month_day_marks(&[a, b], 2025, 4);

        assert!(!marks[14].as_ref().unwrap().multiday);
        assert!(!marks[15].as_ref().unwrap().multiday);
    }

    #[test]
    fn three_day_event_fully_visible_bevels_both_ends() {
        let ev = make_event("2025-04-14", "2025-04-16", true);
        let marks = compute_month_day_marks(&[ev], 2025, 4);

        let start = marks[14].as_ref().unwrap();
        assert!(start.multiday);
        assert!(!start.join_left && start.bevel_left);
        assert!(start.join_right && !start.bevel_right);

        let mid = marks[15].as_ref().unwrap();
        assert!(mid.join_left && mid.join_right);
        assert!(!mid.bevel_left && !mid.bevel_right);

        let end = marks[16].as_ref().unwrap();
        assert!(end.join_left && !end.join_right);
        assert!(!end.bevel_left && end.bevel_right);
    }

    #[test]
    fn event_clipped_at_month_start_is_flat_not_beveled() {
        let ev = make_event("2025-03-30", "2025-04-02", true);
        let marks = compute_month_day_marks(&[ev], 2025, 4);

        let d1 = marks[1].as_ref().unwrap();
        assert!(d1.multiday);
        assert!(
            !d1.join_left && !d1.bevel_left,
            "clipped edge must stay flat, not beveled"
        );
        assert!(d1.join_right);

        let d2 = marks[2].as_ref().unwrap();
        assert!(d2.join_left);
        assert!(
            !d2.join_right && d2.bevel_right,
            "true event end should be beveled"
        );
    }

    #[test]
    fn adjacent_distinct_multiday_events_do_not_merge() {
        let a = make_event("2025-04-14", "2025-04-15", true);
        let b = make_event("2025-04-16", "2025-04-17", true);
        let marks = compute_month_day_marks(&[a, b], 2025, 4);

        let a_end = marks[15].as_ref().unwrap();
        assert!(
            !a_end.join_right && a_end.bevel_right,
            "A's real end must bevel, not join B"
        );

        let b_start = marks[16].as_ref().unwrap();
        assert!(
            !b_start.join_left && b_start.bevel_left,
            "B's real start must bevel, not join A"
        );
    }

    #[test]
    fn longer_multiday_event_wins_over_shorter_overlapping_one() {
        // Both start 4/14 (one grid row: 14th-20th, see module test comment).
        // Short event (14th-16th) listed first so it would win the naive
        // "first event wins" slot fill on the days they both cover; the
        // longer event (14th-19th) should claim those days instead so its
        // bar doesn't get cut at day 16 where the short one ends.
        let short = Event {
            calendar_color: Some("blue".into()),
            ..make_event("2025-04-14", "2025-04-16", true)
        };
        let long = Event {
            calendar_color: Some("blue".into()),
            ..make_event("2025-04-14", "2025-04-19", true)
        };
        let marks = compute_month_day_marks(&[short, long], 2025, 4);

        let start = marks[14].as_ref().unwrap();
        assert!(start.bevel_left, "day 14 is the long span's real start");
        let end = marks[19].as_ref().unwrap();
        assert!(end.bevel_right, "day 19 is the long span's real end");

        // interior days must all join continuously, including day 16 where
        // the shorter event's own end would otherwise have beveled the bar.
        for (i, mark) in marks[15..=18].iter().enumerate() {
            let d = i + 15;
            let m = mark.as_ref().unwrap();
            assert!(
                m.join_left && m.join_right,
                "day {d} should stay joined to the long span, not cut at the short one's end"
            );
        }
    }

    #[test]
    fn all_day_event_color_trumps_timed_event_regardless_of_order() {
        let timed = Event {
            calendar_color: Some("purple".into()),
            ..make_event("2025-04-15 09:00", "2025-04-15 10:00", false)
        };
        let allday = Event {
            calendar_color: Some("blue".into()),
            ..make_event("2025-04-15", "2025-04-16", true)
        };

        let marks = compute_month_day_marks(&[timed.clone(), allday.clone()], 2025, 4);
        assert_eq!(
            marks[15].as_ref().unwrap().color,
            "blue",
            "all-day event should win when listed after the timed event"
        );

        let marks = compute_month_day_marks(&[allday, timed], 2025, 4);
        assert_eq!(
            marks[15].as_ref().unwrap().color,
            "blue",
            "all-day event should win when listed before the timed event"
        );
    }

    #[test]
    fn single_day_event_does_not_break_a_multiday_events_continuity() {
        // A long-running all-day event (14th-17th) with a same-calendar
        // single-day all-day event landing in the middle (15th) — listed
        // *first* so it would win the naive "first event wins" slot fill.
        let single = make_event("2025-04-15", "2025-04-15", true);
        let multi = make_event("2025-04-14", "2025-04-17", true);
        let marks = compute_month_day_marks(&[single, multi], 2025, 4);

        let mid = marks[15].as_ref().unwrap();
        assert!(
            mid.multiday,
            "the multi-day span should win, not the single-day one"
        );
        assert!(
            mid.join_left && mid.join_right,
            "bar must stay continuous through day 15"
        );
    }

    #[test]
    fn timed_single_day_event_does_not_break_a_multiday_events_continuity() {
        let timed = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let multi = make_event("2025-04-14", "2025-04-17", true);
        let marks = compute_month_day_marks(&[timed, multi], 2025, 4);

        let mid = marks[15].as_ref().unwrap();
        assert!(mid.multiday);
        assert!(mid.join_left && mid.join_right);
    }

    // ── compute_layout (iPhone-style nesting) ───────────────────────────────

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// Same-day layout shorthand — every event in these tests falls on
    /// 2025-04-15, so the day-clipped layout matches a whole-event one.
    fn compute_layout(events: &[Event], px_per_hour: f64) -> Vec<(f64, f64)> {
        compute_layout_for_day(events, (2025, 4, 15), px_per_hour)
    }

    #[test]
    fn single_timed_event_takes_full_width() {
        let ev = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let slots = compute_layout(&[ev], 60.0);
        assert_eq!(slots.len(), 1);
        assert!(approx(slots[0].0, 0.0));
        assert!(approx(slots[0].1, 100.0));
    }

    #[test]
    fn sequential_events_both_take_full_width() {
        let a = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let b = make_event("2025-04-15 10:00", "2025-04-15 11:00", false);
        let slots = compute_layout(&[a, b], 60.0);
        assert!(slots
            .iter()
            .all(|&(l, w)| approx(l, 0.0) && approx(w, 100.0)));
    }

    #[test]
    fn same_start_events_split_side_by_side() {
        let a = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let b = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let c = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let slots = compute_layout(&[a, b, c], 60.0);
        for (i, &(left, width)) in slots.iter().enumerate() {
            assert!(approx(width, 100.0 / 3.0), "event {i} width {width}");
            assert!(
                approx(left, i as f64 * 100.0 / 3.0),
                "event {i} left {left}"
            );
        }
    }

    #[test]
    fn staggered_overlap_nests_with_indent_instead_of_shrinking() {
        // B starts 30 min after A: at 60 px/hour that is 30 px, clear of A's
        // title band, so B nests to the right with only the indent lost.
        let a = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let b = make_event("2025-04-15 09:30", "2025-04-15 10:30", false);
        let slots = compute_layout(&[a, b], 60.0);
        assert!(approx(slots[0].0, 0.0));
        assert!(approx(slots[0].1, 100.0));
        assert!(approx(slots[1].0, INDENT_STEP_PCT));
        assert!(approx(slots[1].1, 100.0 - INDENT_STEP_PCT));
    }

    #[test]
    fn three_staggered_overlaps_stay_wide() {
        let a = make_event("2025-04-15 09:00", "2025-04-15 11:00", false);
        let b = make_event("2025-04-15 09:30", "2025-04-15 11:00", false);
        let c = make_event("2025-04-15 10:00", "2025-04-15 11:00", false);
        let slots = compute_layout(&[a, b, c], 60.0);
        // The old algorithm gave all three 33% width; nesting keeps them wide.
        assert!(slots[0].1 >= 99.0);
        assert!(slots[1].1 >= 90.0);
        assert!(slots[2].1 >= 85.0);
        assert!(slots[0].0 < slots[1].0 && slots[1].0 < slots[2].0);
        // Right edges align at the column edge for a clean nested cascade.
        for &(left, width) in &slots {
            assert!(approx(left + width, 100.0));
        }
    }

    #[test]
    fn same_start_group_nests_inside_an_earlier_event() {
        let a = make_event("2025-04-15 08:00", "2025-04-15 12:00", false);
        let b = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let c = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let slots = compute_layout(&[a, b, c], 60.0);
        assert!(approx(slots[0].0, 0.0) && approx(slots[0].1, 100.0));
        // The two same-start events share the nested band side by side.
        let avail = 100.0 - INDENT_STEP_PCT;
        assert!(approx(slots[1].0, INDENT_STEP_PCT));
        assert!(approx(slots[1].1, avail / 2.0));
        assert!(approx(slots[2].0, INDENT_STEP_PCT + avail / 2.0));
        assert!(approx(slots[2].1, avail / 2.0));
    }

    #[test]
    fn close_starts_split_instead_of_nesting() {
        // B starts 10 min after A; at 60 px/hour that is inside A's title band,
        // so B must sit beside A rather than cover A's title.
        let a = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let b = make_event("2025-04-15 09:10", "2025-04-15 10:10", false);
        let slots = compute_layout(&[a, b], 60.0);
        assert!(approx(slots[0].0, 0.0) && approx(slots[0].1, 50.0));
        assert!(approx(slots[1].0, 50.0) && approx(slots[1].1, 50.0));
    }

    #[test]
    fn staggered_chain_anchors_each_group_to_its_first_start() {
        // A chain starting every 30 min: each event is far enough below the
        // previous group's *first* start to nest rather than join it, so the
        // column becomes an indented cascade instead of one group of narrow
        // side-by-side slivers.
        let a = make_event("2025-04-15 09:00", "2025-04-15 12:00", false);
        let b = make_event("2025-04-15 09:30", "2025-04-15 12:00", false);
        let c = make_event("2025-04-15 10:00", "2025-04-15 12:00", false);
        let d = make_event("2025-04-15 10:30", "2025-04-15 12:00", false);
        let slots = compute_layout(&[a, b, c, d], 60.0);
        for (i, &(left, width)) in slots.iter().enumerate() {
            let expected_w = 100.0 - i as f64 * INDENT_STEP_PCT;
            assert!(
                approx(width, expected_w),
                "event {i} width {width}, expected {expected_w} (nested, not split)"
            );
            assert!(
                approx(left + width, 100.0),
                "event {i} right edge should align"
            );
        }
    }

    #[test]
    fn chain_of_short_events_does_not_collapse_into_one_group() {
        // 15-minute starts at 60 px/hour are 15 px apart, inside one title
        // line, so the first two split — but the third is anchored to the
        // group's first start (30 px above) and nests. Each group therefore
        // holds at most the same-start/near-start pair, instead of one group
        // swallowing the whole chain and shrinking every card to a sliver.
        let mk = |mins: i32| {
            let (h, m) = (mins / 60, mins % 60);
            make_event(
                &format!("2025-04-15 {h:02}:{m:02}"),
                "2025-04-15 12:00",
                false,
            )
        };
        let events = vec![
            mk(9 * 60),
            mk(9 * 60 + 15),
            mk(9 * 60 + 30),
            mk(9 * 60 + 45),
        ];
        let slots = compute_layout(&events, 60.0);
        // First pair side by side at half width.
        assert!(approx(slots[0].0, 0.0) && approx(slots[0].1, 50.0));
        assert!(approx(slots[1].0, 50.0) && approx(slots[1].1, 50.0));
        // The next pair nests, and is only split with its own neighbour.
        let avail = 100.0 - INDENT_STEP_PCT;
        assert!(approx(slots[2].0, INDENT_STEP_PCT));
        assert!(approx(slots[2].1, avail / 2.0));
        assert!(approx(slots[3].0, INDENT_STEP_PCT + avail / 2.0));
        assert!(approx(slots[3].1, avail / 2.0));
        for &(_, width) in &slots {
            assert!(width >= 45.0, "width {width} collapsed");
        }
    }

    #[test]
    fn nested_event_full_width_again_after_ancestor_ends() {
        let a = make_event("2025-04-15 09:00", "2025-04-15 10:00", false);
        let b = make_event("2025-04-15 09:30", "2025-04-15 10:30", false);
        let c = make_event("2025-04-15 11:00", "2025-04-15 12:00", false);
        let slots = compute_layout(&[a, b, c], 60.0);
        assert!(approx(slots[2].0, 0.0) && approx(slots[2].1, 100.0));
    }

    #[test]
    fn deep_stack_keeps_a_usable_minimum_width() {
        // 20 long events starting 30 min apart all overlap by the end; the
        // indent shrinks so the deepest level never drops below the floor.
        let events: Vec<Event> = (0..20)
            .map(|i| {
                let mins = 9 * 60 + i * 30;
                let (sh, sm) = (mins / 60, mins % 60);
                make_event(
                    &format!("2025-04-15 {sh:02}:{sm:02}"),
                    "2025-04-15 23:00",
                    false,
                )
            })
            .collect();
        let slots = compute_layout(&events, 60.0);
        for &(left, width) in &slots {
            assert!(
                width >= MIN_LEVEL_WIDTH_PCT - 1e-6,
                "width {width} too small"
            );
            assert!(left + width <= 100.0 + 1e-6);
        }
    }

    // ── compute_layout_for_day (multi-day slice placement) ──────────────────

    #[test]
    fn multiday_tail_does_not_overlap_morning_event_on_end_day() {
        let overnight = make_event("2025-04-15 22:00", "2025-04-16 01:00", false);
        let morning = make_event("2025-04-16 09:00", "2025-04-16 10:00", false);
        let slots = compute_layout_for_day(&[overnight, morning], (2025, 4, 16), 60.0);
        // The overnight slice ends at 01:00, well before 09:00 → both full width.
        assert!(slots
            .iter()
            .all(|&(l, w)| approx(l, 0.0) && approx(w, 100.0)));
    }

    #[test]
    fn multiday_middle_day_is_full_column() {
        let ev = make_event("2025-04-14 09:00", "2025-04-17 17:00", false);
        let slots = compute_layout_for_day(&[ev], (2025, 4, 15), 60.0);
        assert_eq!(slots.len(), 1);
        assert!(approx(slots[0].0, 0.0) && approx(slots[0].1, 100.0));
    }

    #[test]
    fn multiday_event_wrapping_grid_row_breaks_flat_at_the_wrap() {
        let ev = make_event("2025-04-20", "2025-04-22", true);
        let marks = compute_month_day_marks(&[ev], 2025, 4);

        let last_of_row = marks[20].as_ref().unwrap();
        assert!(
            !last_of_row.join_right && !last_of_row.bevel_right,
            "row wrap is not the event's real end — must stay flat, not beveled"
        );

        let first_of_next_row = marks[21].as_ref().unwrap();
        assert!(
            !first_of_next_row.join_left && !first_of_next_row.bevel_left,
            "row wrap is not the event's real start — must stay flat, not beveled"
        );
    }
}
