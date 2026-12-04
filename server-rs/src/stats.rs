//! One second of server load per sample, served by GET /api/health (the same
//! shape the TypeScript server had, so the load test and dashboards read it).

use crate::overcharge::{Load, Overcharge, RoomLoad};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Five minutes of history, enough for a load test step to read back its window.
const HISTORY: usize = 300;
/// The loop-delay probe: how late a 20 ms timer fires.
const PROBE: Duration = Duration::from_millis(20);

pub fn epoch_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

pub struct Stats {
    pub runtime: String,
    started: Instant,
    pub players: AtomicI64,
    pub sockets: AtomicI64,
    pub rooms: AtomicI64,
    egress_bytes: AtomicU64,
    /// Frames dropped because a client's outbox was full, and outbox depth seen at each send.
    dropped_frames: AtomicU64,
    outbox_depth_sum: AtomicU64,
    outbox_sends: AtomicU64,
    /// The overcharge's room budget (f64 bits; infinite: none) and its load score x 100.
    budget_bits: AtomicU64,
    load_x100: AtomicU32,
    ticks: Mutex<Vec<f64>>,
    lateness: Mutex<Vec<f64>>,
    /// How late room ticks started (ms), with the players each served.
    tick_late: Mutex<Vec<(f64, u32)>>,
    /// Each room's last second, as its pacer reported it.
    room_loads: Mutex<Vec<RoomLoad>>,
    samples: Mutex<VecDeque<Value>>,
}

impl Stats {
    pub fn new(runtime: String) -> Stats {
        Stats {
            runtime,
            started: Instant::now(),
            players: AtomicI64::new(0),
            sockets: AtomicI64::new(0),
            rooms: AtomicI64::new(0),
            egress_bytes: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            outbox_depth_sum: AtomicU64::new(0),
            outbox_sends: AtomicU64::new(0),
            budget_bits: AtomicU64::new(f64::INFINITY.to_bits()),
            load_x100: AtomicU32::new(0),
            ticks: Mutex::new(Vec::new()),
            lateness: Mutex::new(Vec::new()),
            tick_late: Mutex::new(Vec::new()),
            room_loads: Mutex::new(Vec::new()),
            samples: Mutex::new(VecDeque::new()),
        }
    }

    /// How long a room tick took (encoding and queueing its frames).
    pub fn record_tick(&self, ms: f64) {
        self.ticks.lock().unwrap().push(ms);
    }

    /// A room tick started `ms` late, for `players` players.
    pub fn record_tick_late(&self, ms: f64, players: usize) {
        self.tick_late.lock().unwrap().push((ms, players as u32));
    }

    /// A room's pacer closed a second.
    pub fn record_room(&self, load: RoomLoad) {
        self.room_loads.lock().unwrap().push(load);
    }

    /// The share of a thread one room may use (infinite: no limit).
    pub fn room_budget(&self) -> f64 {
        f64::from_bits(self.budget_bits.load(Ordering::Relaxed))
    }

    /// A frame went into an outbox already holding `depth` frames (or was dropped).
    pub fn record_outbox(&self, depth: usize, dropped: bool) {
        self.outbox_depth_sum.fetch_add(depth as u64, Ordering::Relaxed);
        self.outbox_sends.fetch_add(1, Ordering::Relaxed);
        if dropped {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Rooms report what they send: frame size times recipients.
    pub fn record_egress(&self, bytes: usize) {
        self.egress_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn uptime_sec(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Body of GET /api/health; `since` (epoch ms) limits the history returned.
    pub fn report(&self, since: f64) -> Value {
        let samples = self.samples.lock().unwrap();
        json!({
            "status": "ok",
            "runtime": self.runtime,
            "now": epoch_ms(),
            "uptimeSec": self.uptime_sec(),
            "latest": samples.back(),
            "samples": samples.iter().filter(|s| s["t"].as_f64().unwrap_or(0.0) > since).collect::<Vec<_>>(),
        })
    }

    /// The latest sample as one line for the chat's System tab (the host's /health).
    pub fn health_line(&self) -> String {
        let up = format_duration(self.uptime_sec());
        let samples = self.samples.lock().unwrap();
        let Some(s) = samples.back() else {
            return format!("Server: up {up}, {}; no load sample yet.", self.runtime);
        };
        let n = |k: &str| s[k].as_f64().unwrap_or(0.0);
        let plural = |v: f64, one: &str, many: &str| format!("{v} {}", if v == 1.0 { one } else { many });
        let parts = [
            format!("{}, {}", plural(n("rooms"), "room", "rooms"), plural(n("players"), "player", "players")),
            format!("CPU {}%", (n("cpu") * 100.0).round()),
            format!("loop p99 {} ms", n("loopP99Ms")),
            format!("tick p99 {} ms", n("tickP99Ms")),
            format!("memory {} MB", n("rssMb")),
            format!("egress {} Mbit/s", n("egressMbps")),
            format!("{} snapshots/s, load {}", n("snapshotHz"), n("load")),
        ];
        format!("Server: up {up}, {} · {}", self.runtime, parts.join(" · "))
    }
}

/// 3725 -> "1h 2m"; under a minute, seconds.
fn format_duration(sec: u64) -> String {
    let (d, h, m) = (sec / 86_400, sec % 86_400 / 3_600, sec % 3_600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{sec}s")
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 * p) as usize).min(sorted.len() - 1)]
}

fn round(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    (v * f).round() / f
}

/// Process CPU time (all threads), in seconds.
fn cpu_seconds() -> f64 {
    cpu_time::ProcessTime::try_now().map_or(0.0, |t| t.as_duration().as_secs_f64())
}

fn rss_mb() -> f64 {
    memory_stats::memory_stats().map_or(0.0, |m| (m.physical_mem as f64 / 1e6).round())
}

/// p of (value, weight) pairs, sorted by value.
fn weighted_percentile(sorted: &[(f64, u32)], p: f64) -> f64 {
    let total: u64 = sorted.iter().map(|&(_, w)| w.max(1) as u64).sum();
    let mut seen = 0u64;
    for &(v, w) in sorted {
        seen += w.max(1) as u64;
        if seen as f64 >= total as f64 * p {
            return v;
        }
    }
    sorted.last().map_or(0.0, |&(v, _)| v)
}

/// Time the runtime's threads spent busy so far, summed, and their number.
fn runtime_busy() -> (Duration, usize) {
    let metrics = tokio::runtime::Handle::current().metrics();
    let workers = metrics.num_workers();
    ((0..workers).map(|w| metrics.worker_total_busy_duration(w)).sum(), workers)
}

/// Start the loop-delay probe and the once-a-second sampler, which feeds the
/// overcharge and publishes its room budget. LOG_STATS=1 prints every sample.
pub fn start(stats: std::sync::Arc<Stats>, mut overcharge: Overcharge) {
    let log = std::env::var("LOG_STATS").as_deref() == Ok("1");
    let probe = stats.clone();
    tokio::spawn(async move {
        loop {
            let expected = tokio::time::Instant::now() + PROBE;
            tokio::time::sleep_until(expected).await;
            let late = tokio::time::Instant::now().saturating_duration_since(expected);
            probe.lateness.lock().unwrap().push(late.as_secs_f64() * 1000.0);
        }
    });
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.tick().await;
        let mut last_cpu = cpu_seconds();
        let mut last_busy = runtime_busy().0;
        let mut last_at = Instant::now();
        loop {
            interval.tick().await;
            let elapsed = last_at.elapsed().as_secs_f64();
            let cpu_now = cpu_seconds();
            let cpu = (cpu_now - last_cpu) / elapsed;
            last_cpu = cpu_now;
            let (busy_now, workers) = runtime_busy();
            let busy = (busy_now - last_busy).as_secs_f64() / (elapsed * workers.max(1) as f64);
            last_busy = busy_now;
            last_at = Instant::now();
            let mut late = std::mem::take(&mut *stats.tick_late.lock().unwrap());
            late.sort_by(|a, b| a.0.total_cmp(&b.0));
            let rooms = std::mem::take(&mut *stats.room_loads.lock().unwrap());
            // What players get: the player-weighted average rate, and the lowest.
            let weight: usize = rooms.iter().map(|r| r.players).sum();
            let snapshot_hz = if weight > 0 {
                (rooms.iter().map(|r| r.hz as f64 * r.players as f64).sum::<f64>() / weight as f64).round()
            } else {
                crate::constants::TICK_RATE as f64
            };
            let snapshot_hz_min = rooms.iter().filter(|r| r.players > 0).map(|r| r.hz).min().unwrap_or(crate::constants::TICK_RATE);
            let mut probe = std::mem::take(&mut *stats.lateness.lock().unwrap());
            probe.sort_by(|a, b| a.total_cmp(b));
            let mut ticks = std::mem::take(&mut *stats.ticks.lock().unwrap());
            ticks.sort_by(|a, b| a.total_cmp(b));
            let egress_mbps = stats.egress_bytes.swap(0, Ordering::Relaxed) as f64 * 8.0 / 1e6 / elapsed;
            let loop_p99 = percentile(&probe, 0.99);
            let late_p95 = weighted_percentile(&late, 0.95);
            let sends = stats.outbox_sends.swap(0, Ordering::Relaxed).max(1);
            let outbox_avg = stats.outbox_depth_sum.swap(0, Ordering::Relaxed) as f64 / sends as f64;
            let dropped = stats.dropped_frames.swap(0, Ordering::Relaxed);
            let load = Load { late_p95_ms: late_p95, busy, egress_mbps, rooms };
            if let Some(budget) = overcharge.observe(&load) {
                stats.budget_bits.store(budget.to_bits(), Ordering::Relaxed);
                if budget.is_finite() {
                    println!("overcharge: a room may use {:.0}% of a thread (load {:.2})", budget * 100.0, overcharge.score);
                } else {
                    println!("overcharge: off (load {:.2})", overcharge.score);
                }
            }
            stats.load_x100.store((overcharge.score * 100.0).round() as u32, Ordering::Relaxed);
            let sample = json!({
                "t": epoch_ms(),
                "rooms": stats.rooms.load(Ordering::Relaxed),
                "players": stats.players.load(Ordering::Relaxed),
                "sockets": stats.sockets.load(Ordering::Relaxed),
                "cpu": round(cpu, 3),
                "loopP99Ms": round(loop_p99, 1),
                "loopMaxMs": round(probe.last().copied().unwrap_or(0.0), 1),
                "tickLateP95Ms": round(late_p95, 1),
                "tickLateP99Ms": round(weighted_percentile(&late, 0.99), 1),
                "tickLateMaxMs": round(late.last().map_or(0.0, |l| l.0), 1),
                "busy": round(busy, 3),
                "roomBudget": if overcharge.budget.is_finite() { json!(round(overcharge.budget, 3)) } else { Value::Null },
                "snapshotHzMin": snapshot_hz_min,
                "ticks": ticks.len(),
                "tickP99Ms": round(percentile(&ticks, 0.99), 2),
                "tickMaxMs": round(ticks.last().copied().unwrap_or(0.0), 2),
                "rssMb": rss_mb(),
                "heapMb": 0,
                "egressMbps": round(egress_mbps, 1),
                "snapshotHz": snapshot_hz,
                "load": stats.load_x100.load(Ordering::Relaxed) as f64 / 100.0,
                "droppedFrames": dropped,
                "outboxAvg": round(outbox_avg, 2),
            });
            if log {
                println!("{sample}");
            }
            let mut samples = stats.samples.lock().unwrap();
            samples.push_back(sample);
            if samples.len() > HISTORY {
                samples.pop_front();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_like_people_say_them() {
        assert_eq!(format_duration(42), "42s");
        assert_eq!(format_duration(125), "2m");
        assert_eq!(format_duration(3_725), "1h 2m");
        assert_eq!(format_duration(90_000), "1d 1h");
    }

    #[test]
    fn health_line_before_the_first_sample() {
        let s = Stats::new("rust".into());
        assert_eq!(s.health_line(), "Server: up 0s, rust; no load sample yet.");
    }
}
