//! Latency histograms: 1 ms buckets up to MAX_MS in a flat array (bots add
//! hundreds of thousands of values per second), mergeable.

pub const MAX_MS: usize = 5000;

#[derive(Clone)]
pub struct Histogram {
    counts: Vec<u32>,
    pub total: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Histogram { counts: vec![0; MAX_MS + 1], total: 0 }
    }
}

impl Histogram {
    pub fn add(&mut self, ms: f64) {
        let b = if ms >= MAX_MS as f64 { MAX_MS } else if ms <= 0.0 { 0 } else { (ms + 0.5).floor() as usize };
        self.counts[b] += 1;
        self.total += 1;
    }

    pub fn merge(&mut self, other: &Histogram) {
        for (a, b) in self.counts.iter_mut().zip(&other.counts) {
            *a += b;
        }
        self.total += other.total;
    }

    /// The value at or below which a share `p` of the values lie; NaN when empty.
    pub fn percentile(&self, p: f64) -> f64 {
        if self.total == 0 {
            return f64::NAN;
        }
        let target = (self.total as f64 * p).ceil() as u64;
        let mut seen = 0u64;
        for (b, n) in self.counts.iter().enumerate() {
            seen += *n as u64;
            if seen >= target {
                return b as f64;
            }
        }
        MAX_MS as f64
    }

    /// Empties it, returning what it held.
    pub fn take(&mut self) -> Histogram {
        std::mem::take(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_and_merging() {
        let mut h = Histogram::default();
        assert!(h.percentile(0.5).is_nan());
        for ms in 1..=100 {
            h.add(ms as f64);
        }
        assert_eq!(h.percentile(0.5), 50.0);
        assert_eq!(h.percentile(0.99), 99.0);
        assert_eq!(h.percentile(1.0), 100.0);
        let mut other = Histogram::default();
        other.add(9_999.0);
        other.add(-3.0);
        h.merge(&other);
        assert_eq!((h.total, h.percentile(1.0), h.percentile(0.0001)), (102, MAX_MS as f64, 0.0));
        assert_eq!(h.take().total, 102);
        assert_eq!(h.total, 0);
    }
}
