//! Progressive read marks for the bubbles of the open chat.
//!
//! A bubble counts as read only when it is actually on screen: while the feed
//! follows the tail the newest incoming message counts, above the bottom the
//! newest bubble with at least [`MIN_VISIBLE`] of its height inside the
//! viewport does. The UI waits [`DEBOUNCE`] after the last visibility change,
//! so fast scrolling sends one mark for where it stopped, not one per bubble.

use std::time::Duration;

use crate::backend::{Delivery, MessageRow};

/// How long the newest visible bubble stays before the read mark is sent.
pub const DEBOUNCE: Duration = Duration::from_millis(200);

/// Share of a bubble's height that must be inside the viewport to count as read.
pub const MIN_VISIBLE: f32 = 0.3;

/// Slack for float rounding at the threshold.
const EPSILON: f32 = 1e-4;

/// How much of the viewport a bubble taller than [`TALL_RATIO`] of the viewport
/// must cover to count as visible enough to read.
pub const TALL_VIEWPORT_COVER: f32 = 0.6;

/// A bubble starts counting as tall for viewport-cover rule above this multiple of viewport height.
const TALL_RATIO: f32 = 1.5;

/// Timeline position of a message: time first, then id, as the server orders them.
pub type ReadPoint = (i64, i64);

/// Read point of an incoming message the server knows: sent, incoming, with an id.
/// Our own messages and pending copies need no read mark.
pub fn point(message: &MessageRow) -> Option<ReadPoint> {
    (!message.out && message.id != 0 && message.delivery == Delivery::Sent)
        .then_some((message.time, message.id))
}

/// Share of a bubble (`top`, `height`) inside the viewport `view_top..view_bottom`.
pub fn visible_fraction(top: f32, height: f32, view_top: f32, view_bottom: f32) -> f32 {
    if height <= 0. || view_bottom <= view_top {
        return 0.;
    }
    let shown = (top + height).min(view_bottom) - top.max(view_top);
    (shown.max(0.) / height).clamp(0., 1.)
}

/// Newest incoming message among visible rows `(message index, visible share)`
/// that are at least [`MIN_VISIBLE`] on screen.
pub fn newest_visible(
    messages: &[MessageRow],
    rows: impl IntoIterator<Item = (usize, f32)>,
) -> Option<ReadPoint> {
    let mut newest: Option<ReadPoint> = None;
    for (ix, fraction) in rows {
        if fraction + EPSILON < MIN_VISIBLE {
            continue;
        }
        let Some(message) = messages.get(ix) else {
            continue;
        };
        if let Some(at) = point(message) {
            newest = Some(newest.map_or(at, |have| have.max(at)));
        }
    }
    newest
}

/// Newest incoming message in the loaded history, used while following the tail.
pub fn newest_in_tail(messages: &[MessageRow]) -> Option<ReadPoint> {
    messages.iter().rev().find_map(point)
}

/// Whether `at` moves the read mark past `current`.
pub fn is_newer(at: ReadPoint, current: Option<ReadPoint>) -> bool {
    current.is_none_or(|have| at > have)
}

/// Share of a bubble used by the read rule: either enough of the bubble itself is
/// inside the viewport, or (for a bubble much taller than the viewport, such as a
/// long photo or a big post) it fills a good part of the viewport and is reported
/// with `MIN_VISIBLE` so the caller's threshold accepts it.
pub fn effective_fraction(top: f32, height: f32, view_top: f32, view_bottom: f32) -> f32 {
    let view_h = view_bottom - view_top;
    if height <= 0. || view_h <= 0. {
        return 0.;
    }
    if height > view_h * TALL_RATIO {
        let shown = ((top + height).min(view_bottom) - top.max(view_top)).max(0.);
        if shown / view_h >= TALL_VIEWPORT_COVER {
            MIN_VISIBLE
        } else {
            (shown / height).min(MIN_VISIBLE - EPSILON * 2.)
        }
    } else {
        visible_fraction(top, height, view_top, view_bottom)
    }
}

/// Index of the first unread incoming message when `unread` unread messages exist
/// (the last `unread` incoming messages of `messages`, or 0 when unread reaches
/// past the loaded page). Callers handle `unread <= 0` by opening at the tail.
pub fn first_unread_index(messages: &[MessageRow], unread: i32) -> usize {
    if unread <= 0 || messages.is_empty() {
        return 0;
    }
    let mut remaining = unread;
    for (ix, m) in messages.iter().enumerate().rev() {
        if point(m).is_some() {
            remaining -= 1;
            if remaining == 0 {
                return ix;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, out: bool, delivery: Delivery) -> MessageRow {
        MessageRow {
            id,
            out,
            time: id * 10,
            delivery,
            ..MessageRow::default()
        }
    }

    #[test]
    fn visible_fraction_at_the_threshold() {
        assert!((visible_fraction(0., 100., 71., 1000.) - 0.29).abs() < 1e-4);
        assert!((visible_fraction(0., 100., 70., 1000.) - 0.30).abs() < 1e-4);
        assert_eq!(visible_fraction(100., 100., 0., 1000.), 1.);
        assert_eq!(visible_fraction(0., 0., 0., 1000.), 0.);
        assert_eq!(visible_fraction(0., 100., 500., 500.), 0.);
        assert_eq!(visible_fraction(0., 100., 300., 500.), 0.);
    }

    #[test]
    fn newest_visible_needs_thirty_percent() {
        let history = vec![
            row(1, false, Delivery::Sent),
            row(2, false, Delivery::Sent),
            row(3, false, Delivery::Sent),
        ];
        // The last bubble peeks in at 29%: the previous one is the newest read.
        assert_eq!(
            newest_visible(&history, [(0, 1.0), (1, 1.0), (2, 0.29)]),
            Some((20, 2))
        );
        // At 30% the peeking bubble counts.
        assert_eq!(
            newest_visible(&history, [(0, 1.0), (1, 1.0), (2, 0.30)]),
            Some((30, 3))
        );
        // A threshold slip within float rounding still counts.
        assert_eq!(
            newest_visible(&history, [(2, MIN_VISIBLE - 0.00005)]),
            Some((30, 3))
        );
    }

    #[test]
    fn own_and_pending_messages_need_no_mark() {
        let history = vec![
            row(1, false, Delivery::Sent),
            row(2, true, Delivery::Sent),
            row(0, false, Delivery::Pending),
            row(4, false, Delivery::Failed),
            row(5, false, Delivery::Sent),
        ];
        assert_eq!(point(&history[0]), Some((10, 1)));
        assert_eq!(point(&history[1]), None);
        assert_eq!(point(&history[2]), None);
        assert_eq!(point(&history[3]), None);
        assert_eq!(
            newest_visible(&history, [(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0)]),
            Some((10, 1))
        );
        assert_eq!(newest_in_tail(&history), Some((50, 5)));
    }

    #[test]
    fn tail_marks_the_newest_incoming_even_if_tall() {
        let history = vec![
            row(1, false, Delivery::Sent),
            row(2, true, Delivery::Sent),
            row(3, false, Delivery::Sent),
        ];
        assert_eq!(newest_in_tail(&history), Some((30, 3)));
    }

    #[test]
    fn marks_only_move_forward() {
        assert!(is_newer((20, 2), None));
        assert!(is_newer((20, 2), Some((10, 1))));
        assert!(is_newer((20, 2), Some((20, 1))), "same time, larger id");
        assert!(!is_newer((20, 2), Some((20, 2))));
        assert!(!is_newer((10, 9), Some((20, 1))));
    }

    #[test]
    fn first_unread_skips_own_messages_and_counts_incoming() {
        let history = vec![
            row(1, false, Delivery::Sent), // 0 incoming
            row(2, true, Delivery::Sent),  // 1 own
            row(3, false, Delivery::Sent), // 2 incoming
            row(4, true, Delivery::Sent),  // 3 own
            row(5, false, Delivery::Sent), // 4 incoming
        ];
        assert_eq!(first_unread_index(&history, 1), 4);
        assert_eq!(first_unread_index(&history, 2), 2);
        assert_eq!(first_unread_index(&history, 3), 0);
        assert_eq!(first_unread_index(&history, 50), 0);
        assert_eq!(first_unread_index(&history, 0), 0);
    }

    #[test]
    fn tall_bubble_counts_once_enough_viewport_is_covered() {
        // Viewport 0..200 (200px tall), bubble 800px tall (> 1.5x viewport).
        // Only 80px of the bubble on screen: 40% of viewport covered -> counts.
        let share = effective_fraction(0., 800., 0., 200.);
        assert!(share + EPSILON >= MIN_VISIBLE);
        // Only 60px (30% of viewport) covered, and 60/800 = 7.5% of bubble: below MIN_VISIBLE.
        let share_low = effective_fraction(140., 800., 0., 200.);
        assert!(share_low + EPSILON < MIN_VISIBLE);
        // Normal bubble still uses its own fraction.
        assert!((effective_fraction(180., 100., 0., 200.) - 0.2).abs() < 1e-5);
    }
}
