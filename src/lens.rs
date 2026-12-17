use crate::controls::{Command, Control};
use std::time::{Duration, Instant};
pub type Roi = ([f32; 6], Instant);
pub fn aligned(a: &[f32; 6], b: &[f32; 6]) -> bool {
    let area = |r: &[f32; 6]| (r[2] - r[0]) * (r[3] - r[1]);
    let i = (a[2].min(b[2]) - a[0].max(b[0])).max(0.) * (a[3].min(b[3]) - a[1].max(b[1])).max(0.);
    let den = area(a) + area(b) - i;
    den > 0. && i / den >= 0.70
}
fn set(v: i32, auto: bool) -> Command {
    Command::Set {
        key: "focus".into(),
        value: v,
        auto,
    }
}
pub struct Sweep {
    original: Control,
    anchor: [f32; 6],
    points: Vec<i32>,
    index: usize,
    best: Option<(i32, f32)>,
    worst: f32,
    sent: Instant,
    ack: Option<Instant>,
    finish: bool,
    samples: Vec<f32>,
    last: Instant,
}
pub enum Progress {
    Wait,
    Move(Command),
    Abort(&'static str),
    Done(i32),
}
impl Sweep {
    pub fn start(c: Control, (a, t): Roi, now: Instant) -> Option<(Self, Command)> {
        if !c.can_manual
            || c.step <= 0
            || c.max <= c.min
            || (!c.auto
                && (c.value < c.min
                    || c.value > c.max
                    || (i64::from(c.value) - i64::from(c.min)) % i64::from(c.step) != 0))
            || (c.auto && !c.can_auto)
        {
            return None;
        }
        let min = i64::from(c.min);
        let step = i64::from(c.step);
        let span = (i64::from(c.max) - min) / step;
        if span == 0 {
            return None;
        }
        let mut points = (0..=4)
            .map(|i| (min + (span * i / 4) * step) as i32)
            .collect::<Vec<_>>();
        if !c.auto {
            points.push(c.value);
        }
        points.sort_unstable();
        points.dedup();
        let cmd = set(points[0], false);
        Some((
            Self {
                original: c,
                anchor: a,
                points,
                index: 0,
                best: None,
                worst: f32::INFINITY,
                sent: now,
                ack: None,
                finish: false,
                samples: vec![],
                last: t,
            },
            cmd,
        ))
    }
    pub fn restore(&self) -> Command {
        set(self.original.value, self.original.auto)
    }
    pub fn tick(&mut self, c: Option<&Control>, r: Option<Roi>, now: Instant) -> Progress {
        let abort = Progress::Abort("Lens focus canceled; restoring prior setting");
        let value = if self.finish {
            self.best.unwrap().0
        } else {
            self.points[self.index]
        };
        if now.duration_since(self.sent) > Duration::from_secs(4) {
            return abort;
        }
        let Some(c) = c else { return abort };
        if c.auto || c.value != value {
            return Progress::Wait;
        }
        if self.finish {
            return Progress::Done(value);
        }
        let ack = *self.ack.get_or_insert(now);
        if let Some((v, at)) = r
            && at > self.last
            && at >= ack + Duration::from_millis(300)
        {
            self.last = at;
            if !aligned(&v, &self.anchor) || v[4] < 0.25 || !v[5].is_finite() {
                return abort;
            }
            self.samples.push(v[5]);
            if self.samples.len() < 2 {
                return Progress::Wait;
            }
            if (self.samples[0] - self.samples[1]).abs()
                > 0.35 * self.samples[0].max(self.samples[1]).max(1.)
            {
                return abort;
            }
            let score = (self.samples[0] + self.samples[1]) * 0.5;
            self.worst = self.worst.min(score);
            if self.best.is_none_or(|(_, b)| score > b) {
                self.best = Some((value, score));
            }
            self.samples.clear();
            self.index += 1;
            self.sent = now;
            self.ack = None;
            if self.index == self.points.len() {
                if self.best.unwrap().1 < 1. || self.best.unwrap().1 < 1.10 * self.worst {
                    return abort;
                }
                self.finish = true;
                return Progress::Move(set(self.best.unwrap().0, false));
            }
            return Progress::Move(set(self.points[self.index], false));
        }
        Progress::Wait
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn control() -> Control {
        Control {
            key: "focus".into(),
            label: "Focus".into(),
            min: 0,
            max: 12,
            step: 3,
            default: 6,
            value: 6,
            auto: true,
            can_auto: true,
            can_manual: true,
        }
    }
    #[test]
    fn chooses_peak_and_requires_two_settled_frames() {
        let now = Instant::now();
        let mut t = now;
        let mut v = [0., 0., 1., 1., 0.9, 1.];
        let (mut s, mut cmd) = Sweep::start(control(), (v, now), now).unwrap();
        for expect in [0, 3, 6, 9, 12] {
            assert!(matches!(cmd,Command::Set{value,auto:false,..} if value==expect));
            let mut c = control();
            c.auto = false;
            c.value = expect;
            assert!(matches!(s.tick(Some(&c), Some((v, t)), t), Progress::Wait));
            v[5] = 100. - ((expect - 6) * (expect - 6)) as f32;
            for _ in 0..2 {
                t += Duration::from_millis(500);
                if let Progress::Move(x) = s.tick(Some(&c), Some((v, t)), t) {
                    cmd = x;
                }
            }
        }
        assert!(matches!(
            cmd,
            Command::Set {
                value: 6,
                auto: false,
                ..
            }
        ));
        assert!(matches!(
            s.restore(),
            Command::Set {
                value: 6,
                auto: true,
                ..
            }
        ));
    }
    #[test]
    fn rejects_no_manual_or_target_jump() {
        let now = Instant::now();
        let v = [0., 0., 0.3, 0.3, 0.9, 30.];
        let mut c = control();
        c.can_manual = false;
        assert!(Sweep::start(c, (v, now), now).is_none());
        let (mut s, _) = Sweep::start(control(), (v, now), now).unwrap();
        let mut c = control();
        c.value = 0;
        c.auto = false;
        assert!(matches!(s.tick(Some(&c), None, now), Progress::Wait));
        let at = now + Duration::from_secs(1);
        assert!(matches!(
            s.tick(Some(&c), Some(([0.6, 0.6, 0.8, 0.8, 0.9, 30.], at)), at),
            Progress::Abort(_)
        ));
    }
}
