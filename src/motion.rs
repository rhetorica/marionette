//! Walking, running and flying to a place, or after somebody.
//!
//! The simulator moves the avatar; all we have is the arrow keys. This
//! decides which are down, a few times a second; `main` presses them.

use aurora_net::control;
use glam::Vec3;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const STEP: Duration = Duration::from_millis(200);
/// Metres per second of an avatar that walks; faster takes running.
const WALKING: f32 = 3.2;
/// No closer by this much in `STUCK_AFTER`: something is in the way.
const PROGRESS: f32 = 0.25;
const STUCK_AFTER: Duration = Duration::from_secs(6);
/// A followed target may drop out of sight for this long.
const LOST_AFTER: Duration = Duration::from_secs(5);
/// Let a followed target get this much further away before moving again.
const SLACK: f32 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Speed {
    Walk,
    Run,
    /// At most this, in m/s.
    Limit(f32),
}

impl Speed {
    pub fn runs(self) -> bool {
        match self {
            Speed::Walk => false,
            Speed::Run => true,
            Speed::Limit(limit) => limit > WALKING,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Goal {
    Place(Vec3),
    Target(Uuid),
}

pub struct Motion {
    pub goal: Goal,
    pub speed: Speed,
    /// Close enough, in metres.
    near: f32,
    until: Option<Instant>,
    seen: Instant,
    closest: (f32, Instant),
    waiting: bool,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Control flags, and the direction to face, if it changes.
    Go(u32, Option<Vec3>),
    Arrived,
    Failed(&'static str),
}

impl Motion {
    pub fn new(goal: Goal, speed: Speed, near: f32, limit: Option<Duration>, now: Instant) -> Motion {
        Motion {
            goal,
            speed,
            near,
            until: limit.map(|limit| now + limit),
            seen: now,
            closest: (f32::INFINITY, now),
            waiting: false,
        }
    }

    /// `target` is where the goal is now, None while a followed one is out of
    /// sight.
    pub fn step(&mut self, position: Vec3, velocity: Vec3, target: Option<Vec3>, flying: bool, now: Instant) -> Step {
        let follows = matches!(self.goal, Goal::Target(_));
        if self.until.is_some_and(|until| now >= until) {
            return Step::Failed(if follows { "time is up" } else { "did not get there in time" });
        }
        let Some(target) = target else {
            return if now >= self.seen + LOST_AFTER {
                Step::Failed("the target is gone")
            } else {
                Step::Go(0, None)
            };
        };
        self.seen = now;
        let way = target - position;
        let level = Vec3::new(way.x, way.y, 0.0);
        // On foot, height is the ground's business.
        let distance = if flying { way.length() } else { level.length() };
        if distance <= self.near + if self.waiting { SLACK } else { 0.0 } {
            if !follows {
                return Step::Arrived;
            }
            self.waiting = true;
            return Step::Go(0, level.try_normalize());
        }
        if std::mem::take(&mut self.waiting) || distance < self.closest.0 - PROGRESS {
            self.closest = (distance, now);
        } else if !follows && now >= self.closest.1 + STUCK_AFTER {
            return Step::Failed("something is in the way");
        }

        // An avatar takes a moment to stop: slow down for the last metres.
        let ahead = distance - self.near;
        let limit = match self.speed {
            Speed::Limit(limit) => limit,
            _ => f32::INFINITY,
        }
        .min(1.5 + ahead * 1.5);
        let speed = if flying { velocity.length() } else { velocity.truncate().length() };
        let mut flags = 0;
        if speed < limit {
            if level.length() > self.near.min(1.0) {
                flags |= control::AT_POS | control::FAST_AT;
            }
            if flying && way.z.abs() > self.near.min(1.0) {
                flags |= control::FAST_UP | if way.z > 0.0 { control::UP_POS } else { control::UP_NEG };
            }
        }
        Step::Go(flags, level.try_normalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORWARD: u32 = control::AT_POS | control::FAST_AT;

    fn to(place: Vec3, now: Instant) -> Motion {
        Motion::new(Goal::Place(place), Speed::Walk, 2.0, Some(Duration::from_secs(60)), now)
    }

    /// Walks a pretend avatar, which reaches its speed at once.
    fn travel(motion: &mut Motion, mut position: Vec3, target: Vec3, flying: bool, speed: f32) -> (Vec3, Step, f32) {
        let start = Instant::now();
        let (mut velocity, mut fastest) = (Vec3::ZERO, 0.0_f32);
        for tick in 0..1000 {
            match motion.step(position, velocity, Some(target), flying, start + STEP * tick) {
                Step::Go(flags, facing) => {
                    velocity = Vec3::ZERO;
                    if flags & control::AT_POS != 0 {
                        velocity += facing.unwrap() * speed;
                    }
                    if flags & control::UP_POS != 0 {
                        velocity.z = speed;
                    } else if flags & control::UP_NEG != 0 {
                        velocity.z = -speed;
                    }
                    position += velocity * STEP.as_secs_f32();
                    fastest = fastest.max(velocity.length());
                }
                end => return (position, end, fastest),
            }
        }
        panic!("never ended, at {position}");
    }

    #[test]
    fn walks_there() {
        let place = Vec3::new(40.0, 10.0, 99.0);
        let (position, end, _) = travel(&mut to(place, Instant::now()), Vec3::ZERO, place, false, 3.2);
        assert_eq!(end, Step::Arrived);
        assert!(
            position.truncate().distance(place.truncate()) <= 2.0,
            "height does not matter on foot"
        );
    }

    #[test]
    fn flies_there() {
        let place = Vec3::new(60.0, 10.0, 80.0);
        let (position, end, _) = travel(&mut to(place, Instant::now()), Vec3::ZERO, place, true, 10.0);
        assert_eq!(end, Step::Arrived);
        assert!(position.distance(place) <= 2.0);
    }

    #[test]
    fn gives_up_when_blocked_or_late() {
        let t = Instant::now();
        let far = Vec3::X * 50.0;
        let place = Some(far);
        let mut motion = to(far, t);
        assert_eq!(
            motion.step(Vec3::ZERO, Vec3::ZERO, place, false, t),
            Step::Go(FORWARD, Some(Vec3::X))
        );
        assert!(matches!(
            motion.step(Vec3::ZERO, Vec3::ZERO, place, false, t + STUCK_AFTER),
            Step::Failed("something is in the way")
        ));
        let mut motion = to(far, t);
        assert!(matches!(
            motion.step(Vec3::ZERO, Vec3::ZERO, place, false, t + Duration::from_secs(60)),
            Step::Failed("did not get there in time")
        ));
    }

    #[test]
    fn follows_until_the_target_is_gone() {
        let t = Instant::now();
        let mut motion = Motion::new(Goal::Target(Uuid::from_u128(9)), Speed::Run, 3.0, None, t);
        let mut at = |x: f32, seconds: u64| {
            let target = (x >= 0.0).then_some(Vec3::X * x);
            motion.step(Vec3::ZERO, Vec3::ZERO, target, false, t + Duration::from_secs(seconds))
        };
        assert_eq!(at(20.0, 0), Step::Go(FORWARD, Some(Vec3::X)));
        assert_eq!(at(20.0, 100), Step::Go(FORWARD, Some(Vec3::X)), "it keeps trying");
        assert_eq!(at(2.5, 101), Step::Go(0, Some(Vec3::X)));
        assert_eq!(at(3.5, 102), Step::Go(0, Some(Vec3::X)), "small steps are ignored");
        assert_eq!(at(4.5, 103), Step::Go(FORWARD, Some(Vec3::X)));
        assert_eq!(at(-1.0, 104), Step::Go(0, None));
        assert_eq!(at(9.0, 107), Step::Go(FORWARD, Some(Vec3::X)), "back in sight");
        assert_eq!(at(-1.0, 112), Step::Failed("the target is gone"));
    }

    #[test]
    fn keeps_to_a_speed_limit() {
        let t = Instant::now();
        let mut motion = Motion::new(Goal::Place(Vec3::X * 50.0), Speed::Limit(2.0), 2.0, None, t);
        let place = Some(Vec3::X * 50.0);
        assert_eq!(motion.step(Vec3::ZERO, Vec3::X * 3.0, place, false, t), Step::Go(0, Some(Vec3::X)));
        assert_eq!(motion.step(Vec3::ZERO, Vec3::X, place, false, t), Step::Go(FORWARD, Some(Vec3::X)));
        assert!(!motion.speed.runs() && Speed::Limit(5.0).runs());
    }
}
