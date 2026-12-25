//! Keeps a scroll moving after the fingers lift, and eases wheel notches in.
//! The app and the HTML reader share one glide, so it carries on when the
//! message slides under the pointer.

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

// A glide covers `speed * GLIDE` pixels, most of it in the first half second.
const GLIDE: f32 = 0.32;
const EASE: f32 = 0.08;
const TOP_SPEED: f32 = 7_000.;
const SLOWEST: f32 = 15.;

#[derive(Default)]
pub struct Momentum {
    // Pixels per second, positive toward the end of the document.
    speed: Cell<f32>,
    // Distance from wheel notches and keys that is still to be shown.
    owed: Cell<f32>,
    over_page: Cell<bool>,
    last: Cell<Option<Instant>>,
}

impl Momentum {
    /// The fingers lifted at this speed.
    pub fn fling(&self, speed: f32, over_page: bool) {
        self.stop();
        if speed.is_finite() {
            self.speed.set(speed.clamp(-TOP_SPEED, TOP_SPEED));
            self.over_page.set(over_page);
        }
    }

    /// Moves the page by this distance over the next few frames.
    pub fn ease(&self, distance: f32) {
        self.speed.set(0.);
        // Reversing takes effect at once instead of finishing the old move.
        let owed = if self.over_page.replace(true) && self.owed.get() * distance > 0. {
            self.owed.get()
        } else {
            0.
        };
        self.owed.set(owed + distance);
    }

    pub fn stop(&self) {
        self.speed.set(0.);
        self.owed.set(0.);
        self.last.set(None);
    }

    /// The message moved under the pointer, so the glide continues there.
    pub fn enter_page(&self) {
        self.over_page.set(true);
    }

    pub fn over_page(&self) -> bool {
        self.over_page.get()
    }

    pub fn active(&self) -> bool {
        self.speed.get() != 0. || self.owed.get() != 0.
    }

    /// Distance to move in this frame, if the glide belongs to the caller.
    pub fn step(&self, page: bool, now: Instant) -> f32 {
        if !self.active() || self.over_page.get() != page {
            return 0.;
        }
        let elapsed = self
            .last
            .replace(Some(now))
            .map_or(Duration::from_millis(16), |last| now.duration_since(last))
            .min(Duration::from_millis(50))
            .as_secs_f32();
        let speed = self.speed.get();
        let slower = speed * (-elapsed / GLIDE).exp();
        self.speed
            .set(if slower.abs() < SLOWEST { 0. } else { slower });
        let owed = self.owed.get();
        let left = owed * (-elapsed / EASE).exp();
        let left = if left.abs() < 0.5 { 0. } else { left };
        self.owed.set(left);
        if !self.active() {
            self.last.set(None);
        }
        (speed - slower) * GLIDE + owed - left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(momentum: &Momentum, page: bool) -> Vec<f32> {
        let mut now = Instant::now();
        let mut steps = Vec::new();
        while momentum.active() && steps.len() < 1_000 {
            steps.push(momentum.step(page, now));
            now += Duration::from_millis(16);
        }
        steps
    }

    #[test]
    fn glides_slow_down_and_end() {
        let momentum = Momentum::default();
        momentum.fling(1_000., true);
        assert_eq!(momentum.step(false, Instant::now()), 0.);
        let steps = run(&momentum, true);
        assert!(steps.windows(2).all(|pair| pair[1] < pair[0]));
        let total: f32 = steps.iter().sum();
        assert!((total - 1_000. * GLIDE).abs() < 10., "{total}");
        assert!(steps.len() < 120, "{} frames", steps.len());
    }

    #[test]
    fn wheel_notches_add_up_and_reverse_at_once() {
        let momentum = Momentum::default();
        momentum.ease(48.);
        momentum.ease(48.);
        assert!((run(&momentum, true).iter().sum::<f32>() - 96.).abs() < 0.01);
        momentum.ease(520.);
        momentum.ease(-48.);
        assert!((run(&momentum, true).iter().sum::<f32>() + 48.).abs() < 0.01);
    }
}
