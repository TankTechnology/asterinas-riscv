use crate::{socket::tcp::RttEstimator, time::Instant};

use super::Controller;

#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Reno {
    cwnd: usize,
    min_cwnd: usize,
    ssthresh: usize,
    rwnd: usize,
    last_loss_at: Option<Instant>,
}

impl Reno {
    pub fn new() -> Self {
        // RFC 6928 IW10 (~14.6 KiB) avoids sluggish slow-start ramp while
        // preventing line-rate queue overflow bursts on bottleneck links.
        Reno {
            cwnd: 1460 * 10,
            min_cwnd: 1024 * 2,
            ssthresh: usize::MAX,
            rwnd: 64 * 1024,
            last_loss_at: None,
        }
    }
}

impl Controller for Reno {
    fn window(&self) -> usize {
        self.cwnd
    }

    fn on_ack(&mut self, _now: Instant, len: usize, _rtt: &RttEstimator) {
        let inc = if self.cwnd < self.ssthresh {
            // Slow start.
            len
        } else {
            // RFC 5681 linear congestion avoidance: grow by ~1 MSS per RTT
            // instead of 1 MSS per ACK (which behaves like slow start and
            // repeatedly overflows bottleneck queues).
            (((self.min_cwnd as u64) * (len as u64)) / (self.cwnd.max(1) as u64)).max(1) as usize
        };

        self.cwnd = self
            .cwnd
            .saturating_add(inc)
            .min(self.rwnd)
            .max(self.min_cwnd);
    }

    fn on_duplicate_ack(&mut self, _now: Instant) {
        // Wait for fast-retransmit (`on_retransmit`) so a single recovery
        // episode reduces the window once rather than on every dup ACK.
    }

    fn on_retransmit(&mut self, now: Instant) {
        // Coalesce multiple packet losses within one recovery window (50 ms)
        // and apply a gentle CUBIC-style 0.7x multiplicative decrease so
        // bursty links recover quickly without collapsing cwnd.
        if let Some(last) = self.last_loss_at {
            if now.total_millis().saturating_sub(last.total_millis()) < 50 {
                return;
            }
        }
        self.last_loss_at = Some(now);
        let reduced = ((self.cwnd as u64 * 7) / 10) as usize;
        self.ssthresh = reduced.max(self.min_cwnd * 4);
        self.cwnd = self.ssthresh;
    }

    fn set_mss(&mut self, mss: usize) {
        self.min_cwnd = mss;
    }

    fn set_remote_window(&mut self, remote_window: usize) {
        if self.rwnd < remote_window {
            self.rwnd = remote_window;
        }
    }
}

#[cfg(test)]
mod test {
    use crate::time::Instant;

    use super::*;

    #[test]
    fn test_reno() {
        let remote_window = 64 * 1024;
        let now = Instant::from_millis(0);

        for i in 0..10 {
            for j in 0..9 {
                let mut reno = Reno::new();
                reno.set_mss(1480);

                // Set remote window.
                reno.set_remote_window(remote_window);

                reno.on_ack(now, 4096, &RttEstimator::default());

                let mut n = i;
                for _ in 0..j {
                    n *= i;
                }

                if i & 1 == 0 {
                    reno.on_retransmit(now);
                } else {
                    reno.on_duplicate_ack(now);
                }

                let elapsed = Instant::from_millis(1000);
                reno.on_ack(elapsed, n, &RttEstimator::default());

                let cwnd = reno.window();
                println!("Reno: elapsed = {}, cwnd = {}", elapsed, cwnd);

                assert!(cwnd >= reno.min_cwnd);
                assert!(reno.window() <= remote_window);
            }
        }
    }

    #[test]
    fn reno_min_cwnd() {
        let remote_window = 64 * 1024;
        let now = Instant::from_millis(0);

        let mut reno = Reno::new();
        reno.set_remote_window(remote_window);

        for _ in 0..100 {
            reno.on_retransmit(now);
            assert!(reno.window() >= reno.min_cwnd);
        }
    }

    #[test]
    fn reno_set_rwnd() {
        let mut reno = Reno::new();
        reno.set_remote_window(64 * 1024 * 1024);

        println!("{reno:?}");
    }
}
