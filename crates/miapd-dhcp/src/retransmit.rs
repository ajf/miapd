//! RFC 8415 §15 retransmission timing. Design brief §8: "Apply
//! jitter/backoff per RFC 8415 §15 (SOL_MAX_RT etc.) — do not hand-roll
//! arbitrary retransmit constants; use the RFC values."

use rand::Rng;
use std::time::Duration;

/// The fixed parameters for one message exchange's retransmission
/// schedule (RFC 8415 §15, Table): initial/max retransmission timeout,
/// and optional caps on retransmission count/duration (zero means
/// "unbounded").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetransmitParams {
    pub irt: Duration,
    pub mrt: Duration,
    pub mrc: u32,
    pub mrd: Duration,
}

impl RetransmitParams {
    /// SOL_TIMEOUT=1s, SOL_MAX_RT=120s, unbounded count/duration — a
    /// client solicits until it gets an Advertise.
    pub const SOLICIT: Self = Self {
        irt: Duration::from_secs(1),
        mrt: Duration::from_secs(120),
        mrc: 0,
        mrd: Duration::ZERO,
    };

    /// REQ_TIMEOUT=1s, REQ_MAX_RT=30s, REQ_MAX_RC=10.
    pub const REQUEST: Self = Self {
        irt: Duration::from_secs(1),
        mrt: Duration::from_secs(30),
        mrc: 10,
        mrd: Duration::ZERO,
    };

    /// REN_TIMEOUT=10s, REN_MAX_RT=600s. `mrd` should be set to the
    /// remaining time until T2 by the caller (RFC 8415 §18.2.4).
    pub fn renew(mrd: Duration) -> Self {
        Self {
            irt: Duration::from_secs(10),
            mrt: Duration::from_secs(600),
            mrc: 0,
            mrd,
        }
    }

    /// REB_TIMEOUT=10s, REB_MAX_RT=600s. `mrd` should be set to the
    /// remaining time until the prefix's valid lifetime expires.
    pub fn rebind(mrd: Duration) -> Self {
        Self {
            irt: Duration::from_secs(10),
            mrt: Duration::from_secs(600),
            mrc: 0,
            mrd,
        }
    }
}

/// Drives one message exchange's retransmission schedule. Construct with
/// [`RetransmitParams`], call [`Self::current`] for how long to wait for a
/// reply, and [`Self::retransmit`] each time that wait elapses — `None`
/// means give up (MRC or MRD exceeded).
pub struct RetransmitTimer {
    params: RetransmitParams,
    rt: Duration,
    rc: u32,
    elapsed: Duration,
}

impl RetransmitTimer {
    pub fn new(params: RetransmitParams) -> Self {
        let rt = Self::jittered(params.irt);
        Self {
            params,
            rt,
            rc: 0,
            elapsed: Duration::ZERO,
        }
    }

    /// How long to wait for a response before the next retransmission.
    pub fn current(&self) -> Duration {
        self.rt
    }

    /// Number of retransmissions sent so far (0 before the first resend).
    pub fn retransmit_count(&self) -> u32 {
        self.rc
    }

    /// Advance the schedule after a timeout with no response. Returns the
    /// new wait duration, or `None` if MRC/MRD has been exceeded and the
    /// exchange should be abandoned (falling back to Soliciting, per the
    /// design brief's state diagram).
    pub fn retransmit(&mut self) -> Option<Duration> {
        self.elapsed += self.rt;
        self.rc += 1;

        if self.params.mrc != 0 && self.rc >= self.params.mrc {
            return None;
        }
        if self.params.mrd != Duration::ZERO && self.elapsed >= self.params.mrd {
            return None;
        }

        let doubled = self.rt.saturating_mul(2);
        let next = if self.params.mrt != Duration::ZERO && doubled > self.params.mrt {
            Self::jittered(self.params.mrt)
        } else {
            Self::jittered(doubled)
        };
        self.rt = next;
        Some(self.rt)
    }

    /// RT +/- RAND*RT, where RAND is uniform in [-0.1, 0.1] (RFC 8415 §15).
    fn jittered(base: Duration) -> Duration {
        let factor = rand::thread_rng().gen_range(-0.1..=0.1_f64);
        Duration::from_secs_f64((base.as_secs_f64() * (1.0 + factor)).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn within_jitter(actual: Duration, base: Duration) {
        let lo = base.as_secs_f64() * 0.9;
        let hi = base.as_secs_f64() * 1.1;
        let actual = actual.as_secs_f64();
        assert!(
            actual >= lo && actual <= hi,
            "{actual} not within +/-10% of {base:?}"
        );
    }

    #[test]
    fn initial_rt_is_jittered_irt() {
        let timer = RetransmitTimer::new(RetransmitParams::SOLICIT);
        within_jitter(timer.current(), Duration::from_secs(1));
    }

    #[test]
    fn rt_doubles_until_capped_at_mrt() {
        let mut timer = RetransmitTimer::new(RetransmitParams::REQUEST);
        let mrt = RetransmitParams::REQUEST.mrt;
        let mut prev = timer.current();
        while let Some(next) = timer.retransmit() {
            // Never exceeds MRT plus jitter headroom.
            assert!(next <= mrt.mul_f64(1.11), "{next:?} exceeds jittered MRT");
            if prev.mul_f64(2.0) <= mrt {
                // Still in the doubling regime: next = jittered(2 * prev),
                // so it must land within +/-10% of exactly double.
                assert!(
                    next >= prev.mul_f64(1.79) && next <= prev.mul_f64(2.21),
                    "{next:?} is not ~double {prev:?}"
                );
            }
            prev = next;
        }
        // The schedule terminating at all is REQ_MAX_RC's doing, covered
        // by request_gives_up_after_mrc.
    }

    #[test]
    fn request_gives_up_after_mrc() {
        let mut timer = RetransmitTimer::new(RetransmitParams::REQUEST);
        let mut gave_up = false;
        for _ in 0..RetransmitParams::REQUEST.mrc + 1 {
            if timer.retransmit().is_none() {
                gave_up = true;
                break;
            }
        }
        assert!(
            gave_up,
            "REQUEST must give up after REQ_MAX_RC retransmissions"
        );
        assert_eq!(timer.retransmit_count(), RetransmitParams::REQUEST.mrc);
    }

    #[test]
    fn solicit_never_gives_up() {
        let mut timer = RetransmitTimer::new(RetransmitParams::SOLICIT);
        for _ in 0..50 {
            assert!(timer.retransmit().is_some());
        }
    }

    #[test]
    fn renew_gives_up_at_mrd() {
        let mut timer = RetransmitTimer::new(RetransmitParams::renew(Duration::from_secs(5)));
        // IRT is ~10s (jittered), already >= a 5s MRD, so the very first
        // retransmit should exceed the deadline.
        assert!(timer.retransmit().is_none());
    }
}
