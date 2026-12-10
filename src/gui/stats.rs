//! Transfer rates from byte counters, and how the window writes them.

use crate::proto::Link;
use std::time::Instant;

/// How quickly a rate follows a change, in seconds.
const SMOOTHING: f64 = 1.5;

/// Bytes per second of a growing byte counter, smoothed so the number does not flicker.
#[derive(Debug, Default, Clone)]
pub struct Rate {
    last: Option<(u64, Instant)>,
    value: f64,
}

impl Rate {
    /// Takes the counter's value at `now`.
    pub fn update(&mut self, total: u64, now: Instant) {
        if let Some((bytes, at)) = self.last {
            let secs = now.saturating_duration_since(at).as_secs_f64();
            if secs <= 0.0 {
                // Same instant: the bytes count towards the next sample.
                return;
            }
            let now_rate = total.saturating_sub(bytes) as f64 / secs;
            self.value += (1.0 - (-secs / SMOOTHING).exp()) * (now_rate - self.value);
        }
        self.last = Some((total, now));
    }

    pub fn get(&self) -> f64 {
        self.value
    }
}

/// German notation with 1000 steps: `812 B/s`, `12,3 KB/s`, `0,9 MB/s`, `4,8 MB/s`.
/// From 100 KB/s on in MB/s, so film transfer reads alike in every row.
pub fn format_rate(bytes_per_sec: f64) -> String {
    let b = bytes_per_sec.max(0.0);
    let (value, unit) = if b < 999.5 {
        return format!("{} B/s", b.round() as u64);
    } else if b < 99_950.0 {
        (b / 1e3, "KB/s")
    } else {
        (b / 1e6, "MB/s")
    };
    format!("{value:.1} {unit}").replace('.', ",")
}

/// `true` for rates that show as `0 B/s`.
pub fn is_zero(bytes_per_sec: f64) -> bool {
    bytes_per_sec < 0.5
}

/// `Direkt · 12 ms` or `Relay · 48 ms`.
pub fn format_link(link: &Link) -> String {
    let kind = if link.relay { "Relay" } else { "Direkt" };
    format!("{kind} · {} ms", link.rtt.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rates_in_german() {
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(0.4), "0 B/s");
        assert_eq!(format_rate(812.0), "812 B/s");
        assert_eq!(format_rate(999.6), "1,0 KB/s");
        assert_eq!(format_rate(4_800_000.0), "4,8 MB/s");
        assert_eq!(format_rate(12_345.0), "12,3 KB/s");
        assert_eq!(format_rate(99_960.0), "0,1 MB/s");
        assert_eq!(format_rate(900_000.0), "0,9 MB/s");
    }

    #[test]
    fn link_text() {
        let link = Link {
            relay: true,
            rtt: Duration::from_millis(48),
            sent: 0,
            received: 0,
        };
        assert_eq!(format_link(&link), "Relay · 48 ms");
    }

    #[test]
    fn rate_settles_on_a_steady_flow() {
        let t = Instant::now();
        let mut r = Rate::default();
        r.update(0, t);
        assert_eq!(r.get(), 0.0);
        for i in 1..=40u64 {
            r.update(i * 250_000, t + Duration::from_millis(250 * i));
        }
        // 250 KB every 250 ms.
        assert!((r.get() - 1e6).abs() < 1e4, "{}", r.get());
        // Repeated sample at the same instant changes nothing.
        let before = r.get();
        r.update(10_000_000, t + Duration::from_millis(250 * 40));
        assert_eq!(r.get(), before);
    }
}
