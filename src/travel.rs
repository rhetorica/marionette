//! Where the bot belongs, and how it gets back there: after a login that
//! ended somewhere else, and after leaving a region about to restart.
//!
//! This only decides; `main` asks it and does the teleporting.

use glam::Vec3;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// A region is usually back a minute or two after it went down.
const RESTART_TAKES: Duration = Duration::from_secs(120);
/// A kick this long after the announced restart is still the restart's.
const RESTART_LATE: Duration = Duration::from_secs(600);
/// Let the region settle after a login before leaving it again.
const SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub region: String,
    pub position: Vec3,
}

impl Place {
    pub fn is_in(&self, region: &str) -> bool {
        self.region.eq_ignore_ascii_case(region)
    }
}

pub struct Travel {
    evacuate_to: Option<Place>,
    /// Go back after a login that ended somewhere else.
    go_back: bool,
    retry: Duration,
    home: Option<Place>,
    here: Option<Place>,
    /// Not where we belong; `due` is when to try to get there.
    away: bool,
    due: Option<Instant>,
    /// The next arrival is a login's.
    logging_in: bool,
    /// The next arrival is one the operator asked for.
    by_hand: bool,
    restart: Option<Instant>,
}

impl Travel {
    pub fn new(home: Option<Place>, evacuate_to: Option<Place>, go_back: bool, retry: Duration) -> Travel {
        Travel {
            evacuate_to,
            go_back,
            retry,
            home,
            here: None,
            away: false,
            due: None,
            logging_in: true,
            by_hand: false,
            restart: None,
        }
    }

    pub fn here(&self) -> Option<&Place> {
        self.here.as_ref()
    }

    /// Where to go back to, while we are not there.
    pub fn owed(&self) -> Option<&Place> {
        self.home.as_ref().filter(|_| self.away)
    }

    pub fn due(&self) -> Option<Instant> {
        self.due.filter(|_| self.away && self.here.is_some())
    }

    pub fn login_started(&mut self) {
        self.here = None;
        self.logging_in = true;
        self.by_hand = false;
    }

    pub fn operator_teleport(&mut self) {
        self.by_hand = true;
    }

    pub fn teleport_failed(&mut self) {
        self.by_hand = false;
    }

    pub fn arrived(&mut self, place: Place, now: Instant) {
        let logging_in = std::mem::take(&mut self.logging_in);
        let by_hand = std::mem::take(&mut self.by_hand);
        let at_home = self.home.as_ref().is_none_or(|home| home.is_in(&place.region));
        if self.here.as_ref().is_none_or(|here| !here.is_in(&place.region)) {
            self.restart = None;
        }
        self.here = Some(place.clone());
        if at_home || by_hand || !(self.away || logging_in && self.go_back) {
            self.home = Some(place);
            self.away = false;
            self.due = None;
        } else if !self.away {
            self.away = true;
            self.due = Some(now + SETTLE);
        }
    }

    /// The region restarts in `left`. Where to go, if we are to leave.
    pub fn restarting(&mut self, left: Duration, now: Instant) -> Option<Place> {
        let here = self.here.as_ref()?;
        self.restart = Some(now + left);
        let refuge = self.evacuate_to.clone().filter(|refuge| !refuge.is_in(&here.region))?;
        // Already away: this is some other region on the way home.
        if !self.home.as_ref()?.is_in(&here.region) {
            return None;
        }
        self.away = true;
        self.due = Some(now + left + RESTART_TAKES);
        Some(refuge)
    }

    pub fn restart_cancelled(&mut self, now: Instant) {
        self.restart = None;
        match (&self.home, &self.here) {
            (Some(home), Some(here)) if home.is_in(&here.region) => (self.away, self.due) = (false, None),
            _ => self.due = self.due.map(|_| now),
        }
    }

    /// Being thrown out now is the restart's doing.
    pub fn restart_expected(&self, now: Instant) -> bool {
        self.restart.is_some_and(|at| now < at + RESTART_LATE)
    }

    /// Where to teleport now, to get back. Each answer is one attempt.
    pub fn attempt(&mut self, now: Instant) -> Option<Place> {
        if self.due()? > now {
            return None;
        }
        self.due = Some(now + self.retry);
        self.owed().cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETRY: Duration = Duration::from_secs(60);

    fn at(region: &str) -> Place {
        Place {
            region: region.into(),
            position: Vec3::ONE,
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn goes_back_after_a_login_elsewhere() {
        let t = Instant::now();
        let mut travel = Travel::new(None, None, true, RETRY);
        travel.arrived(at("Eisa"), t);
        assert_eq!((travel.due(), travel.owed()), (None, None));

        travel.login_started();
        travel.arrived(at("Da Boom"), t);
        assert_eq!(travel.owed(), Some(&at("Eisa")));
        assert_eq!(travel.attempt(t), None);
        assert_eq!(travel.attempt(t + secs(5)), Some(at("Eisa")));
        assert_eq!(travel.attempt(t + secs(6)), None, "one attempt at a time");
        assert_eq!(travel.attempt(t + secs(65)), Some(at("Eisa")));
        travel.arrived(at("eisa"), t + secs(66));
        assert_eq!((travel.due(), travel.owed()), (None, None));
    }

    #[test]
    fn stays_where_it_was_taken() {
        let t = Instant::now();
        let mut travel = Travel::new(None, None, true, RETRY);
        travel.arrived(at("Eisa"), t);
        travel.arrived(at("Da Boom"), t);
        travel.login_started();
        travel.arrived(at("Da Boom"), t);
        assert_eq!(travel.owed(), None);
    }

    #[test]
    fn stays_after_a_login_elsewhere_when_told_to() {
        let mut travel = Travel::new(Some(at("Eisa")), None, false, RETRY);
        travel.arrived(at("Da Boom"), Instant::now());
        assert_eq!(travel.owed(), None);
    }

    #[test]
    fn the_operator_wins() {
        let t = Instant::now();
        let mut travel = Travel::new(Some(at("Eisa")), None, true, RETRY);
        travel.arrived(at("Da Boom"), t);
        travel.operator_teleport();
        travel.teleport_failed();
        assert_eq!(travel.owed(), Some(&at("Eisa")));
        travel.operator_teleport();
        travel.arrived(at("Ahern"), t);
        assert_eq!(travel.owed(), None);
    }

    #[test]
    fn leaves_before_a_restart_and_returns() {
        let t = Instant::now();
        let mut travel = Travel::new(None, Some(at("Hub")), true, RETRY);
        travel.arrived(at("Eisa"), t);
        assert_eq!(travel.restarting(secs(300), t), Some(at("Hub")));
        assert!(travel.restart_expected(t + secs(400)));
        assert_eq!(
            travel.restarting(secs(240), t + secs(60)),
            Some(at("Hub")),
            "still there: try again"
        );
        travel.arrived(at("Hub"), t + secs(70));
        assert!(!travel.restart_expected(t + secs(71)));
        assert_eq!(travel.restarting(secs(60), t + secs(80)), None, "the hub restarts too");
        assert_eq!(travel.attempt(t + secs(419)), None);
        assert_eq!(travel.attempt(t + secs(420)), Some(at("Eisa")));
    }

    #[test]
    fn a_restart_without_a_refuge_is_sat_out() {
        let t = Instant::now();
        let mut travel = Travel::new(None, None, true, RETRY);
        travel.arrived(at("Eisa"), t);
        assert_eq!(travel.restarting(secs(60), t), None);
        assert!(travel.restart_expected(t + secs(61)));
        assert!(!travel.restart_expected(t + secs(661)));
        assert_eq!(travel.owed(), None);
    }

    #[test]
    fn a_cancelled_restart() {
        let t = Instant::now();
        let mut travel = Travel::new(None, Some(at("Hub")), true, RETRY);
        travel.arrived(at("Eisa"), t);
        travel.restarting(secs(300), t);
        travel.restart_cancelled(t);
        assert_eq!(travel.owed(), None);
        travel.restarting(secs(300), t);
        travel.arrived(at("Hub"), t);
        travel.restart_cancelled(t);
        assert_eq!(travel.attempt(t), Some(at("Eisa")));
    }
}
