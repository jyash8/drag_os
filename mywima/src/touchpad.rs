//! Minimal touchpad support: taps become button clicks.
//!
//! A *tap* is a press that is released again quickly and without the pointer
//! moving much. Consecutive taps are counted and the count decides the
//! button:
//!
//! | taps | button  |
//! |------|---------|
//! | 1    | left    |
//! | 2    | right   |
//! | 3    | middle  |
//!
//! A tap is not acted on immediately. A click that is acted on straight away
//! cannot be turned into a right click when a second tap follows a moment
//! later, so the click is held back until the double-tap window has passed
//! without another tap. That is the same trade-off every desktop makes for
//! double clicks, and it is the price of telling "one tap" and "two taps"
//! apart.
//!
//! Two sources feed the detector:
//!
//! * the buttons of a device that is a touchpad (a press and a release), and
//! * the touch events of a device that reports touches.
//!
//! The button path is the one that works in a guest without udev: libinput
//! classifies a device as a touch device from its udev properties, and the
//! guest has no udev, so the touch events never arrive.

use std::time::{Duration, Instant};

/// How long a press may last and still count as a tap.
const TAP_MAX_DURATION: Duration = Duration::from_millis(250);
/// How far the pointer may move (in output pixels) and still count as a tap.
const TAP_MAX_MOVEMENT: f64 = 12.0;
/// How long after the first tap of a group a following tap still belongs to
/// that group.
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(320);

/// The button a group of taps means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapButton {
    Left,
    Right,
    Middle,
}

impl TapButton {
    /// The evdev button code for this button.
    pub fn code(self) -> u16 {
        match self {
            TapButton::Left => 0x110,
            TapButton::Right => 0x111,
            TapButton::Middle => 0x112,
        }
    }

    /// The button a group of `count` taps means.
    fn for_count(count: u32) -> TapButton {
        match count {
            2 => TapButton::Right,
            3 => TapButton::Middle,
            _ => TapButton::Left,
        }
    }
}

/// The press/touch that is currently down.
#[derive(Debug, Clone, Copy)]
struct Down {
    at: Instant,
    pos: Option<(f64, f64)>,
}

/// The group of consecutive taps that is being built up.
#[derive(Debug, Clone, Copy)]
struct Group {
    /// When the first tap of the group happened.
    since: Instant,
    /// How many taps the group has so far.
    count: u32,
}

/// Turns taps into button clicks.
#[derive(Debug, Default)]
pub struct TouchTaps {
    /// The press/touch that is currently down, if any.
    down: Option<Down>,
    /// The group of taps that is waiting for the double-tap window to close.
    group: Option<Group>,
}

impl TouchTaps {
    /// A finger went down at `pos` (output pixels).
    pub fn touch_down(&mut self, now: Instant, pos: (f64, f64)) {
        self.down = Some(Down {
            at: now,
            pos: Some(pos),
        });
    }

    /// The finger moved to `pos` (output pixels). A touch that wanders too
    /// far is a drag, not a tap.
    pub fn touch_motion(&mut self, pos: (f64, f64)) {
        if let Some(down) = self.down {
            let dx = pos.0 - down.pos.unwrap_or(pos).0;
            let dy = pos.1 - down.pos.unwrap_or(pos).1;
            if (dx * dx + dy * dy).sqrt() > TAP_MAX_MOVEMENT {
                self.down = None;
            }
        }
    }

    /// The finger lifted. Returns the button the tap means, but only when no
    /// further tap can change the answer.
    pub fn touch_up(&mut self, now: Instant) -> Option<TapButton> {
        let down = self.down.take()?;
        self.finish_tap(now, down.at)
    }

    /// The finger was lifted somewhere else (the touch was cancelled): no
    /// tap.
    pub fn touch_cancel(&mut self) {
        self.down = None;
    }

    /// The double-tap window closed: a group of one or two taps is now
    /// final and becomes a click.
    pub fn expire(&mut self, now: Instant) -> Option<TapButton> {
        let group = self.group?;
        if now.duration_since(group.since) <= DOUBLE_TAP_WINDOW {
            return None;
        }
        self.group = None;
        Some(TapButton::for_count(group.count))
    }

    /// True while a click is waiting for the double-tap window to close.
    pub fn has_pending(&self) -> bool {
        self.group.is_some()
    }

    /// A tap happened: count it, and report the button if the group is
    /// already final.
    fn finish_tap(&mut self, now: Instant, started: Instant) -> Option<TapButton> {
        if now.duration_since(started) > TAP_MAX_DURATION {
            // Too slow to be a tap: a drag or a long press.
            return None;
        }
        let count = match self.group {
            Some(group) if now.duration_since(group.since) <= DOUBLE_TAP_WINDOW => group.count + 1,
            _ => 1,
        };
        self.group = Some(Group { since: now, count });
        if count >= 3 {
            // Three taps cannot be extended any further, so the answer is
            // already known.
            self.group = None;
            return Some(TapButton::for_count(count));
        }
        None
    }
}
