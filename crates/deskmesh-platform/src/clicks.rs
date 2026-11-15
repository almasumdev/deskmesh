//! Counts clicks in a row. macOS apps don't work out double clicks from
//! timing: they read a click count from each event, so whoever creates the
//! events has to supply it.

use std::time::{Duration, Instant};

use crate::MouseButton;

/// How far apart two clicks can be and still count as one double click.
const NEARBY: f64 = 4.0;

#[derive(Clone, Copy)]
struct Press {
    button: MouseButton,
    at: Instant,
    position: (f64, f64),
    count: i64,
}

#[derive(Default)]
pub struct ClickCounter {
    last: Option<Press>,
}

impl ClickCounter {
    /// Records a press and returns which click in a row it is, starting at 1.
    pub fn press(
        &mut self,
        button: MouseButton,
        position: (f64, f64),
        now: Instant,
        interval: Duration,
    ) -> i64 {
        let count = match self.last {
            Some(last)
                if last.button == button
                    && now.duration_since(last.at) <= interval
                    && (position.0 - last.position.0).abs() <= NEARBY
                    && (position.1 - last.position.1).abs() <= NEARBY =>
            {
                last.count + 1
            }
            _ => 1,
        };
        self.last = Some(Press {
            button,
            at: now,
            position,
            count,
        });
        count
    }

    /// The count of `button`'s latest press, for its release and for drags
    /// while it is held. A double-click-and-drag selects by word because of
    /// this.
    pub fn count_of(&self, button: MouseButton) -> i64 {
        self.last
            .filter(|last| last.button == button)
            .map_or(1, |last| last.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_millis(500);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn quick_presses_count_up_and_keep_their_count_for_the_release() {
        let mut clicks = ClickCounter::default();
        let start = Instant::now();
        let left = MouseButton::Left;
        assert_eq!(clicks.press(left, (10.0, 10.0), start, INTERVAL), 1);
        assert_eq!(clicks.count_of(left), 1);
        assert_eq!(
            clicks.press(left, (10.0, 10.0), after(start, 200), INTERVAL),
            2
        );
        assert_eq!(clicks.count_of(left), 2);
        assert_eq!(
            clicks.press(left, (10.0, 10.0), after(start, 400), INTERVAL),
            3
        );
        assert_eq!(clicks.count_of(left), 3);
    }

    #[test]
    fn slow_presses_stay_single() {
        let mut clicks = ClickCounter::default();
        let start = Instant::now();
        let left = MouseButton::Left;
        clicks.press(left, (10.0, 10.0), start, INTERVAL);
        assert_eq!(
            clicks.press(left, (10.0, 10.0), after(start, 600), INTERVAL),
            1
        );
    }

    #[test]
    fn a_press_elsewhere_starts_again() {
        let mut clicks = ClickCounter::default();
        let start = Instant::now();
        let left = MouseButton::Left;
        clicks.press(left, (10.0, 10.0), start, INTERVAL);
        assert_eq!(
            clicks.press(left, (13.0, 8.0), after(start, 100), INTERVAL),
            2,
            "a small slip of the hand still counts"
        );
        assert_eq!(
            clicks.press(left, (40.0, 8.0), after(start, 200), INTERVAL),
            1
        );
    }

    #[test]
    fn another_button_starts_again() {
        let mut clicks = ClickCounter::default();
        let start = Instant::now();
        clicks.press(MouseButton::Left, (10.0, 10.0), start, INTERVAL);
        assert_eq!(
            clicks.press(
                MouseButton::Right,
                (10.0, 10.0),
                after(start, 100),
                INTERVAL
            ),
            1
        );
        assert_eq!(clicks.count_of(MouseButton::Left), 1);
    }
}
