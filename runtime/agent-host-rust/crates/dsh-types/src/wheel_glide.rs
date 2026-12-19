use crate::tokens::Point;
use std::time::Duration;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    #[default]
    Mouse,
    Trackpad,
    Other,
}
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ScrollEvent {
    pub view_id: u64,
    pub device: u64,
    pub kind: PointerKind,
    pub position: Point,
    pub delta: Point,
    pub time_stamp: Duration,
    pub embedder_id: u64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dispatch {
    PassThrough,
    /// Send now and schedule a frame while `is_ticking()`.
    Start(ScrollEvent),
    /// A frame is already pending. Do not schedule a second one.
    Queued,
}
#[derive(Debug, Default)]
pub struct WheelGlide {
    left: Point,
    from: Option<ScrollEvent>,
    at: Option<Duration>,
}
impl WheelGlide {
    pub const NOTCH: f64 = 40.;
    pub const TAU: f64 = 0.07;
    pub const MOST: f64 = 1200.;
    pub fn is_ticking(&self) -> bool {
        self.from.is_some()
    }
    /// Non-scroll events bypass the state machine entirely.
    pub fn take(&mut self, event: ScrollEvent) -> Dispatch {
        let d = event.delta;
        if event.kind != PointerKind::Mouse || d.x.hypot(d.y) < Self::NOTCH {
            return Dispatch::PassThrough;
        }
        let previous = self.from.replace(event);
        if let Some(old) = previous
            && (event.view_id != old.view_id
                || event.device != old.device
                || (event.position.x - old.position.x).hypot(event.position.y - old.position.y)
                    > 80.)
        {
            self.left = Point::default();
        }
        let add = |tail: f64, delta: f64| {
            if tail * delta < 0. {
                delta
            } else {
                tail + delta
            }
        };
        self.left.x = add(self.left.x, d.x);
        self.left.y = add(self.left.y, d.y);
        let len = self.left.x.hypot(self.left.y);
        if len > Self::MOST {
            self.left.x = self.left.x / len * Self::MOST;
            self.left.y = self.left.y / len * Self::MOST;
        }
        if previous.is_none() {
            Dispatch::Start(self.step(event, 1. / 60.))
        } else {
            Dispatch::Queued
        }
    }
    pub fn tick(&mut self, now: Duration) -> Option<ScrollEvent> {
        let from = self.from?;
        let dt = self.at.replace(now).map_or(1. / 60., |last| {
            now.saturating_sub(last).as_micros() as f64 / 1e6
        });
        Some(self.step(from, dt.clamp(1. / 240., 1. / 20.)))
    }
    fn step(&mut self, from: ScrollEvent, dt: f64) -> ScrollEvent {
        let ratio = 1. - (-dt / Self::TAU).exp();
        let mut delta = Point {
            x: self.left.x * ratio,
            y: self.left.y * ratio,
        };
        if (self.left.x - delta.x).hypot(self.left.y - delta.y) < 0.75 {
            delta = self.left;
            self.from = None;
            self.at = None;
        }
        self.left.x -= delta.x;
        self.left.y -= delta.y;
        ScrollEvent { delta, ..from }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wheel(y: f64) -> ScrollEvent {
        ScrollEvent {
            delta: Point { x: 0., y },
            ..Default::default()
        }
    }
    fn drain(g: &mut WheelGlide) -> Vec<f64> {
        let mut sent = vec![];
        for i in 1..=200 {
            let Some(e) = g.tick(Duration::from_micros(16667 * i)) else {
                break;
            };
            sent.push(e.delta.y);
        }
        assert!(!g.is_ticking());
        sent
    }
    fn start(g: &mut WheelGlide, y: f64) -> f64 {
        let Dispatch::Start(e) = g.take(wheel(y)) else {
            panic!("expected immediate step")
        };
        e.delta.y
    }
    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }
    #[test]
    fn notch_is_conserved_and_decelerates() {
        let mut g = WheelGlide::default();
        let first = start(&mut g, 100.);
        close(first, 100. * (1. - (-1f64 / 4.2).exp()));
        let mut steps = vec![first];
        steps.extend(drain(&mut g));
        close(steps.iter().sum(), 100.);
        assert!((8..=24).contains(&steps.len()));
        assert!(
            steps[1..steps.len() - 1]
                .windows(2)
                .all(|s| s[1] <= s[0] + 1e-9)
        );
        assert!(g.tick(Duration::from_secs(1)).is_none());
    }
    #[test]
    fn notches_add_and_reverse_immediately() {
        let mut g = WheelGlide::default();
        let first = start(&mut g, 100.);
        assert_eq!(g.take(wheel(100.)), Dispatch::Queued);
        close(first + drain(&mut g).iter().sum::<f64>(), 200.);
        start(&mut g, 100.);
        g.tick(Duration::ZERO);
        g.tick(Duration::from_micros(16667));
        assert_eq!(g.take(wheel(-100.)), Dispatch::Queued);
        let sent = drain(&mut g);
        assert!(sent.iter().all(|d| *d < 0.));
        close(sent.iter().sum(), -100.);
    }
    #[test]
    fn pane_device_or_view_drops_previous_tail() {
        let mut g = WheelGlide::default();
        for event in [
            ScrollEvent {
                position: Point { x: 80.01, y: 0. },
                ..wheel(100.)
            },
            ScrollEvent {
                device: 5,
                ..wheel(100.)
            },
            ScrollEvent {
                view_id: 7,
                ..wheel(100.)
            },
        ] {
            start(&mut g, 300.);
            assert_eq!(g.take(event), Dispatch::Queued);
            close(drain(&mut g).iter().sum(), 100.);
        }
    }
    #[test]
    fn exactly_eighty_pixels_keeps_tail() {
        let mut g = WheelGlide::default();
        let first = start(&mut g, 40.);
        g.take(ScrollEvent {
            position: Point { x: 48., y: 64. },
            ..wheel(40.)
        });
        close(first + drain(&mut g).iter().sum::<f64>(), 80.);
    }
    #[test]
    fn precision_trackpad_and_other_inputs_pass_through() {
        let mut g = WheelGlide::default();
        for e in [
            wheel(6.),
            wheel(39.99),
            ScrollEvent {
                kind: PointerKind::Trackpad,
                ..wheel(100.)
            },
            ScrollEvent {
                kind: PointerKind::Other,
                ..wheel(100.)
            },
        ] {
            assert_eq!(g.take(e), Dispatch::PassThrough);
        }
        assert!(!g.is_ticking());
    }
    #[test]
    fn diagonal_cap_and_independent_axis_reversal() {
        let mut g = WheelGlide::default();
        let e = ScrollEvent {
            delta: Point { x: 900., y: 1200. },
            ..Default::default()
        };
        let Dispatch::Start(first) = g.take(e) else {
            panic!()
        };
        close(g.left.x + first.delta.x, 720.);
        close(g.left.y + first.delta.y, 960.);
        g.take(ScrollEvent {
            delta: Point { x: -40., y: 5. },
            ..e
        });
        close(g.left.x, -40.);
        close(g.left.y + first.delta.y, 965.);
    }
    #[test]
    fn first_tick_clamps_and_metadata() {
        let mut g = WheelGlide::default();
        let e = ScrollEvent {
            time_stamp: Duration::from_secs(1),
            embedder_id: 9,
            view_id: 3,
            device: 7,
            ..wheel(100.)
        };
        g.take(e);
        for (now, dt) in [(2000, 1. / 60.), (2001, 1. / 240.), (5000, 1. / 20.)] {
            let before = g.left.y;
            let step = g.tick(Duration::from_millis(now)).unwrap();
            close(step.delta.y, before * (1. - (-dt / 0.07f64).exp()));
            assert_eq!(
                step,
                ScrollEvent {
                    delta: step.delta,
                    ..e
                }
            );
        }
    }
    #[test]
    fn subpixel_remainder_is_sent_once() {
        let mut g = WheelGlide::default();
        start(&mut g, 100.);
        let mut last = 0.;
        while g.is_ticking() {
            let before = g.left.y;
            last = g.tick(Duration::from_millis(1)).unwrap().delta.y;
            if !g.is_ticking() {
                assert_eq!(last, before);
            }
        }
        assert!(last > 0. && last < 0.8);
        assert_eq!(g.left, Point::default());
    }
}
