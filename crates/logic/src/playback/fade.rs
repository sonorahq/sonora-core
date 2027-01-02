use std::time::Duration;

use music::VOLUME_RAMP;

/// Which transport action the listener requested. Each direction has its own duration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fade {
    Pause,
    Resume,
}

/// A multiplier on the current volume, independent of the listener's saved level.
pub struct FadeRamp {
    from: f32,
    to: f32,
    ramp: Duration,
    finish: Duration,
}

impl Fade {
    pub const MAX_MS: u16 = 2000;

    /// Starts from silence on resume and full volume on pause. When reversing a fade,
    /// pass the last multiplier so only the remaining distance takes time.
    pub fn ramp(self, ms: u16, current: Option<f32>) -> FadeRamp {
        let to = match self {
            Self::Pause => 0.,
            Self::Resume => 1.,
        };
        let from = current.unwrap_or(1. - to).clamp(0., 1.);
        let duration =
            Duration::from_millis(u64::from(ms.min(Self::MAX_MS))).mul_f32((to - from).abs());
        // The output smooths each change. Send the final gain early enough for it
        // to settle before the source is paused, even for a short reversal.
        let ramp = duration.saturating_sub(VOLUME_RAMP);
        let finish = match self {
            Self::Pause => duration,
            Self::Resume => ramp,
        };
        FadeRamp {
            from,
            to,
            ramp,
            finish,
        }
    }
}

impl FadeRamp {
    /// Returns the gain multiplier and whether the transport command can finish.
    /// The caller can stop ticking on completion, including at time zero when disabled.
    pub fn at(&self, elapsed: Duration) -> (f32, bool) {
        if elapsed >= self.ramp {
            return (self.to, elapsed >= self.finish);
        }
        let t = elapsed.as_secs_f32() / self.ramp.as_secs_f32();
        (self.from + (self.to - self.from) * t, false)
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Fade, VOLUME_RAMP};

    #[test]
    fn pause_waits_for_the_output_but_resume_can_finish_early() {
        let duration = Duration::from_millis(100);
        let out = Fade::Pause.ramp(100, None);
        let back = Fade::Resume.ramp(100, None);
        assert_eq!(out.at(duration - VOLUME_RAMP), (0., false));
        assert_eq!(back.at(duration - VOLUME_RAMP), (1., true));
        assert_eq!(out.at(duration), (0., true));
        assert_eq!(out.at(Duration::from_secs(5)), (0., true));
    }

    #[test]
    fn reversing_twice_keeps_the_level_and_shortens_the_ramp() {
        let out = Fade::Pause.ramp(225, None);
        let (half, _) = out.at(Duration::from_millis(100));
        assert_eq!(half, 0.5);
        let back = Fade::Resume.ramp(250, Some(half));
        assert_eq!(back.at(Duration::ZERO), (half, false));
        assert_eq!(back.at(Duration::from_millis(100)), (1., true));
        let (level, _) = back.at(Duration::from_millis(50));
        let again = Fade::Pause.ramp(200, Some(level));
        assert_eq!(again.at(Duration::ZERO), (0.75, false));
        assert_eq!(again.at(Duration::from_millis(150)), (0., true));
    }

    #[test]
    fn disabled_and_already_at_target_finish_at_once() {
        for (direction, target) in [(Fade::Pause, 0.), (Fade::Resume, 1.)] {
            assert_eq!(
                direction.ramp(0, Some(0.3)).at(Duration::ZERO),
                (target, true)
            );
            assert_eq!(
                direction.ramp(100, Some(target)).at(Duration::ZERO),
                (target, true)
            );
        }
    }

    #[test]
    fn short_fades_respond_on_the_first_tick_in_both_directions() {
        let tick = Duration::from_millis(10);
        let (up, _) = Fade::Resume.ramp(100, None).at(tick);
        let (down, _) = Fade::Pause.ramp(100, None).at(tick);
        assert!(up > 0.1 && down < 0.9);
        assert!((up + down - 1.).abs() < f32::EPSILON);
        let short = Fade::Pause.ramp(10, None);
        assert_eq!(short.at(Duration::ZERO), (0., false));
        assert_eq!(short.at(tick), (0., true));
    }
}
