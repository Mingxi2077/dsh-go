use std::{f64::consts::TAU, time::Duration};

pub struct AppMotion;
impl AppMotion {
    pub const PRESS: Duration = Duration::from_millis(90);
    pub const GLASS_IN: Duration = Duration::from_millis(120);
    pub const QUICK: Duration = Duration::from_millis(160);
    pub const STANDARD: Duration = Duration::from_millis(240);
    pub const COLLAPSE: Duration = Duration::from_millis(280);
    pub const PAGE: Duration = Duration::from_millis(300);
    pub const PUSH: Duration = Duration::from_millis(300);
    pub const EMPHASIZED: Duration = Duration::from_millis(340);
    pub const PUSH_FLUID: Duration = Duration::from_millis(360);
    pub const SHEET_IN: Duration = Duration::from_millis(380);
    pub const SHEET_OUT: Duration = Duration::from_millis(260);
    pub const SLOW: Duration = Duration::from_millis(480);
    pub const BREATH: Duration = Duration::from_millis(2400);
    pub const STAGGER: Duration = Duration::from_millis(30);
    // SpringCurve durations, sampled at 4 ms like motion.dart (see regression test).
    pub const POP: Duration = Duration::from_millis(388);
    pub const THUMB: Duration = Duration::from_millis(412);
    pub const RISE_DURATION: Duration = Duration::from_millis(544);
    pub const STAGGER_LIMIT: usize = 8;
    pub const RISE: f64 = 8.;
    pub const PRESS_SCALE: f64 = 0.97;
    pub const PRESS_SPRING: DampedSpring = DampedSpring::new(0.150, 0.);
    pub const LAYOUT_SPRING: DampedSpring = DampedSpring::new(0.350, 0.);
    pub const SHEET_SPRING: DampedSpring = DampedSpring::new(0.500, 0.);
    pub const FLING_SPRING: DampedSpring = DampedSpring::new(0.500, 0.15);
    pub const RELEASE_SPRING: DampedSpring = DampedSpring::new(0.320, 0.45);
    pub const POP_SPRING: DampedSpring = DampedSpring::new(0.380, 0.2);
    pub const THUMB_SPRING: DampedSpring = DampedSpring::new(0.320, 0.15);
    pub const RISE_SPRING: DampedSpring = DampedSpring::new(0.420, 0.18);
}

#[derive(Debug, Clone, Copy)]
pub struct CubicBezier(pub f64, pub f64, pub f64, pub f64);
impl CubicBezier {
    pub const STD: Self = Self(0.2, 0., 0., 1.);
    pub const ENTER: Self = Self(0.05, 0.7, 0.1, 1.);
    pub const EXIT: Self = Self(0.3, 0., 0.8, 0.15);
    pub const COLLAPSE: Self = Self(0.645, 0.045, 0.355, 1.);
    pub const GLIDE: Self = Self(0.32, 0.72, 0., 1.);
    pub const SHEET_RISE: Self = Self(0.2, 0.9, 0.25, 1.);
    pub const SHEET_FALL: Self = Self(0.215, 0.61, 0.355, 1.);

    pub fn solve(self, p: f64) -> f64 {
        if p <= 0. || p >= 1. {
            return p.clamp(0., 1.);
        }
        let Self(x1, y1, x2, y2) = self;
        let axis = |t: f64, a: f64, b: f64| {
            let u = 1. - t;
            3. * u * u * t * a + 3. * u * t * t * b + t * t * t
        };
        let (mut lo, mut hi) = (0., 1.);
        for _ in 0..48 {
            let t = (lo + hi) * 0.5;
            if axis(t, x1, x2) < p { lo = t } else { hi = t }
        }
        axis((lo + hi) * 0.5, y1, y2)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DampedSpring {
    omega: f64,
    zeta: f64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringSample {
    pub position: f64,
    pub velocity: f64,
}
impl DampedSpring {
    /// Unit mass, duration in seconds. Positive bounce overshoots.
    pub const fn new(seconds: f64, bounce: f64) -> Self {
        assert!(seconds > 0. && bounce > -1. && bounce <= 1.);
        Self {
            omega: TAU / seconds,
            zeta: if bounce > 0. {
                1. - bounce
            } else {
                1. / (1. + bounce)
            },
        }
    }
    pub fn stiffness(self) -> f64 {
        self.omega * self.omega
    }
    pub fn damping(self) -> f64 {
        2. * self.zeta * self.omega
    }
    pub fn damping_ratio(self) -> f64 {
        self.zeta
    }
    pub fn settle_velocity_limit(self, from: f64, to: f64, velocity: f64) -> f64 {
        let limit = (to - from) * self.damping() / 2.;
        if limit > 0. {
            velocity.min(limit)
        } else {
            velocity.max(limit)
        }
    }
    pub fn sample(self, from: f64, to: f64, velocity: f64, seconds: f64) -> SpringSample {
        let x = from - to;
        let t = seconds;
        let a = self.damping() / 2.;
        let b = velocity + a * x;
        let (offset, speed) = if self.zeta < 1. {
            let w = self.omega * (1. - self.zeta * self.zeta).sqrt();
            let (sin, cos) = (w * t).sin_cos();
            let decay = (-a * t).exp();
            let y = x * cos + b / w * sin;
            (decay * y, decay * (b * cos - x * w * sin - a * y))
        } else if self.zeta == 1. {
            let decay = (-a * t).exp();
            let y = x + b * t;
            (decay * y, decay * (b - a * y))
        } else {
            let d = self.omega * (self.zeta * self.zeta - 1.).sqrt();
            let fast = -a - d;
            let slow = self.stiffness() / fast;
            let c = (velocity - fast * x) / (slow - fast);
            let u = c * (slow * t).exp();
            let v = (x - c) * (fast * t).exp();
            (u + v, slow * u + fast * v)
        };
        SpringSample {
            position: to + offset,
            velocity: speed,
        }
    }
    pub fn settle(
        self,
        from: f64,
        to: f64,
        velocity: f64,
        seconds: f64,
        landing: bool,
        extent: f64,
    ) -> SpringSample {
        let start = if landing {
            self.settle_velocity_limit(from, to, velocity)
        } else {
            velocity
        };
        let state = self.sample(from, to, start, seconds);
        if (state.position - to).abs() < 0.001 * extent {
            SpringSample {
                position: to,
                velocity: 0.,
            }
        } else {
            state
        }
    }
    pub fn curve_duration(self, within: f64) -> Duration {
        let mut last = 4;
        for ms in (4..4000).step_by(4) {
            if (self.sample(0., 1., 0., ms as f64 / 1000.).position - 1.).abs() > within {
                last = ms + 4;
            }
        }
        Duration::from_millis(last)
    }
}

pub fn rubber_band(offset: f64, limit: f64) -> f64 {
    (1. - 1. / (offset.abs() * 0.55 / limit + 1.)) * limit * offset.signum()
}

/// Feed monotonic elapsed time here for animation only. Keep deadlines on the raw clock.
#[derive(Default, Clone, Debug)]
pub struct VisualClock {
    pub enabled: bool,
    last: Option<Duration>,
    skipped: Duration,
}
impl VisualClock {
    pub const MAX_STEP: Duration = Duration::from_millis(34);
    pub fn adjust(&mut self, raw: Duration) -> Duration {
        if let Some(last) = self.last.replace(raw)
            && self.enabled
        {
            self.skipped += (raw - last).saturating_sub(Self::MAX_STEP);
        }
        raw - self.skipped
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{AppMotion as M, CubicBezier as B, *};
    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-10, "{a} != {b}")
    }
    #[test]
    fn duration_table() {
        assert_eq!(
            [
                M::PRESS,
                M::GLASS_IN,
                M::QUICK,
                M::STANDARD,
                M::COLLAPSE,
                M::PAGE,
                M::PUSH,
                M::EMPHASIZED,
                M::PUSH_FLUID,
                M::SHEET_IN,
                M::SHEET_OUT,
                M::SLOW,
                M::BREATH,
                M::STAGGER
            ]
            .map(|d| d.as_millis()),
            [
                90, 120, 160, 240, 280, 300, 300, 340, 360, 380, 260, 480, 2400, 30
            ]
        );
    }
    #[test]
    fn bezier_inverts_x_before_y() {
        for (curve, mid) in [
            (B::STD, 0.8778336048097608),
            (B::ENTER, 0.9502474753240218),
            (B::EXIT, 0.15399819195884135),
            (B::COLLAPSE, 0.516875),
            (B::GLIDE, 0.9548094094936647),
            (B::SHEET_RISE, 0.956737576818689),
            (B::SHEET_FALL, 0.8750941162570911),
        ] {
            close(curve.solve(0.), 0.);
            close(curve.solve(1.), 1.);
            close(curve.solve(0.5), mid);
            let mut last = 0.;
            for i in 1..=100 {
                let y = curve.solve(i as f64 / 100.);
                assert!(y >= last);
                last = y;
            }
        }
    }
    #[test]
    fn zero_x_slope_at_start() {
        close(CubicBezier(0., 1., 0., 1.).solve(0.001), 0.271);
    }
    #[test]
    fn parameters_match_flutter() {
        for (s, t, b) in [
            (M::PRESS_SPRING, 0.15, 0.),
            (M::LAYOUT_SPRING, 0.35, 0.),
            (M::SHEET_SPRING, 0.5, 0.),
            (M::FLING_SPRING, 0.5, 0.15),
            (M::RELEASE_SPRING, 0.32, 0.45),
            (M::POP_SPRING, 0.38, 0.2),
            (M::THUMB_SPRING, 0.32, 0.15),
            (M::RISE_SPRING, 0.42, 0.18),
        ] {
            close(s.stiffness(), TAU * TAU / (t * t));
            close(s.damping(), 2. * (1. - b) * TAU / t);
        }
        close(DampedSpring::new(1., -0.5).damping_ratio(), 2.);
    }
    #[test]
    fn all_regimes_obey_initial_state_and_equation() {
        for b in [-0.4, 0., 0.4] {
            let s = DampedSpring::new(0.5, b);
            let at = |t| s.sample(2., -4., 3., t);
            close(at(0.).position, 2.);
            close(at(0.).velocity, 3.);
            close(at(10.).position, -4.);
            close(at(10.).velocity, 0.);
            let h = 1e-6;
            let t = 0.12;
            let state = at(t);
            let accel = (at(t + h).velocity - at(t - h).velocity) / (2. * h);
            assert!(
                (accel + s.damping() * state.velocity + s.stiffness() * (state.position + 4.))
                    .abs()
                    < 1e-6
            );
            assert!(
                ((at(t + h).position - at(t - h).position) / (2. * h) - state.velocity).abs()
                    < 1e-7
            );
            assert_eq!(s.sample(0., 1., 0., 0.3).position > 1., b > 0.);
        }
    }
    #[test]
    fn spring_curve_durations() {
        assert_eq!(M::POP_SPRING.curve_duration(0.01), M::POP);
        assert_eq!(M::THUMB_SPRING.curve_duration(0.002), M::THUMB);
        assert_eq!(M::RISE_SPRING.curve_duration(0.002), M::RISE_DURATION);
    }
    #[test]
    fn landing_preserves_opposing_velocity_and_snaps() {
        let s = M::SHEET_SPRING;
        close(s.settle_velocity_limit(0., 1., 99.), TAU * 2.);
        close(s.settle_velocity_limit(1., 0., -99.), -TAU * 2.);
        close(s.settle_velocity_limit(0., 1., -99.), -99.);
        close(s.settle(0., 1., 99., 0., false, 1.).velocity, 99.);
        assert_eq!(
            s.settle(0., 1., 99., 1., true, 1.),
            SpringSample {
                position: 1.,
                velocity: 0.
            }
        );
    }
    #[test]
    fn rubber_band_resists_and_saturates() {
        close(rubber_band(0., 48.), 0.);
        close(rubber_band(48., 48.), 48. * 0.55 / 1.55);
        close(rubber_band(-12., 48.), -rubber_band(12., 48.));
        assert!(rubber_band(1e6, 48.) < 48.);
    }
    #[test]
    fn visual_time_only_drops_excess() {
        let mut c = VisualClock::default();
        let ms = Duration::from_millis;
        assert_eq!(c.adjust(ms(600)), ms(600));
        c.enabled = true;
        assert_eq!(c.adjust(ms(617)), ms(617));
        assert_eq!(c.adjust(ms(1000)), ms(651));
        assert_eq!(c.adjust(ms(1100)), ms(685));
        c.enabled = false;
        assert_eq!(c.adjust(ms(2100)), ms(1685));
        c.reset();
        assert_eq!(c.adjust(ms(42)), ms(42));
    }
}
