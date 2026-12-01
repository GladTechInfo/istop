//! Machine state: joins the samplers, works out rates, keeps history and the
//! damped copies the bars are drawn from.

use crate::power::{self, Battery, Rapl};
use crate::procs::{Detail, Procs};
use crate::sys::{self, CpuShare, DiskIo, Mem, Mount, Stat, TempSensor};
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

/// History columns, one per second of sampled time: ten minutes, whatever the
/// sampling rate.
pub const HISTORY: usize = 600;

/// Asymmetric damping, in the manner of a shock absorber: quick to compress,
/// slow to rebound. A rising edge reaches the bar almost at once so a spike is
/// never missed, whilst the fall is damped so the bar settles rather than
/// flickering. Symmetric smoothing would blunt the spikes too, and the spikes
/// are the one thing worth seeing.
///
/// These are **time constants in seconds**, not fixed per-sample weights, so
/// the feel is the same at any refresh rate. Converted per frame as
/// `alpha = 1 - exp(-dt / tau)`.
const ATTACK_RATIO: f64 = 3.0;
pub const DEFAULT_DAMPING_S: f64 = 4.0;

/// Percentage points below which a bar counts as having arrived.
const SETTLED: f64 = 0.1;

/// Seconds-to-90% converted to the time constant the filter actually uses.
pub fn damping_tau(seconds: f64) -> f64 {
    (seconds.clamp(0.2, 30.0)) / std::f64::consts::LN_10
}

/// A figure with a damped display copy. The raw value is never altered, so
/// `--once`, the history and every printed figure stay honest.
#[derive(Clone, Copy, Default, Debug)]
pub struct Damped {
    pub raw: f64,
    pub shown: f64,
}

impl Damped {
    pub fn get(&self, smooth: bool) -> f64 {
        if smooth {
            self.shown
        } else {
            self.raw
        }
    }

    /// One frame of the filter. Returns whether it is still visibly travelling;
    /// within `SETTLED` the gap is closed outright, so a settled bar reads
    /// exactly the sampled figure.
    fn glide(&mut self, dt: f64, attack: f64, decay: f64) -> bool {
        let tau = if self.raw > self.shown { attack } else { decay };
        self.shown += (self.raw - self.shown) * (1.0 - (-dt / tau).exp());
        if (self.raw - self.shown).abs() < SETTLED {
            self.shown = self.raw;
            false
        } else {
            true
        }
    }
}

/// One column per second of sampled time: each column is the time-weighted
/// mean of the samples in that second.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub ring: VecDeque<f64>,
    acc: f64,
    acc_t: f64,
}

impl History {
    /// Adds a sample: `value` held for the `dt` seconds just ended.
    ///
    /// The sample is split at every second boundary it crosses. The piece
    /// before a boundary closes the current column, each whole second after
    /// it is a column at the sample's own value, and only the piece after the
    /// last boundary is carried, still at the sample's value. Carrying the
    /// column's blended mean instead would leak each column into the next.
    pub fn add(&mut self, value: f64, mut dt: f64) {
        while self.acc_t + dt >= 1.0 {
            let take = 1.0 - self.acc_t;
            // `acc` now covers exactly one second, so it is the column's mean.
            let mean = self.acc + value * take;
            if self.ring.len() == HISTORY {
                self.ring.pop_front();
            }
            self.ring.push_back(mean);
            dt -= take;
            self.acc = 0.0;
            self.acc_t = 0.0;
        }
        self.acc += value * dt;
        self.acc_t += dt;
    }

    pub fn last(&self, n: usize) -> impl Iterator<Item = f64> + '_ {
        self.ring.iter().skip(self.ring.len().saturating_sub(n)).copied()
    }
}

pub struct Disk {
    pub mount: Mount,
    /// Busy %, one column per second, for the row's histogram.
    pub busy_hist: History,
    pub read_bps: Option<f64>,
    pub write_bps: Option<f64>,
    /// Share of the interval the device had I/O in flight.
    pub busy_pct: Option<f64>,
    /// ZFS pools only, beside the physical figures above: reads through the
    /// pool's datasets and zvols (ARC hits in), and writes into the ARC
    /// from any source (`zfs receive` included; parity out).
    pub logical_read_bps: Option<f64>,
    pub logical_write_bps: Option<f64>,
}

pub struct Net {
    pub name: String,
    pub physical: bool,
    pub speed_mbit: Option<u64>,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_total: u64,
    pub tx_total: u64,
    pub rx_hist: History,
    pub tx_hist: History,
}

pub struct App {
    pub host: String,
    pub cpu_model: String,
    pub threads: usize,

    prev_stat: Option<Stat>,
    pub share: CpuShare,
    /// TOTAL, USER, SYSTEM, IOWAIT, STEAL.
    pub cpu_bars: [Damped; 5],
    pub cores: Vec<Damped>,
    pub cpu_hist: History,
    pub ctxt_per_s: f64,
    pub intr_per_s: f64,
    pub running: u64,
    pub blocked: u64,
    pub load: [f64; 3],
    pub kthreads: u64,
    pub uptime_s: f64,

    temp_sensor: Option<TempSensor>,
    pub temp_c: Option<f64>,
    pub temp_crit_c: f64,
    pub temp_bar: Damped,
    pub freq_mhz: Option<f64>,
    pub freq_max_mhz: Option<f64>,
    pub freq_bar: Damped,

    pub mem: Mem,
    /// Where each part of the USED bar ends, as % of total memory: used,
    /// cache, clean ARC, ZFS dirty. The last one is where the bar ends.
    ///
    /// Stacked bars are smoothed by their part *ends* rather than the parts
    /// themselves. The ends are in order, and the filter keeps them in order,
    /// so the parts never overlap or push the bar past its true end while
    /// memory moves from one part to another.
    pub used_ends: [Damped; 4],
    /// Where each part of the ZFS ARC bar ends, as % of `c_max`, in the order
    /// of `ArcStats::parts`.
    pub arc_ends: [Damped; 5],
    pub swap_bar: Damped,
    /// ARC hit rate over the last interval, %. None before the second sample
    /// and over an interval with no ARC reads at all.
    pub arc_hit: Option<f64>,
    pub arc_miss_per_s: f64,
    /// ARC misses per second, one column per second.
    pub arc_miss_hist: History,
    /// Lifetime (hits, misses) at the previous sample.
    prev_arc: Option<(u64, u64)>,

    pub disks: Vec<Disk>,
    prev_io: HashMap<String, DiskIo>,
    prev_objset: HashMap<String, sys::ObjsetIo>,
    /// Running `zfs send` and `zfs receive` processes at the last sample, by PID.
    prev_streams: HashMap<i32, sys::ZfsStream>,

    rapl: Option<Rapl>,
    pub cpu_watts: Option<f64>,
    pub cpu_limit_w: Option<f64>,
    pub watts_bar: Damped,
    pub battery: Option<Battery>,
    /// The container istop itself runs in.
    pub own_container: Option<String>,

    zfs: Option<sys::Zfs>,

    /// The process whose detail box is open.
    pub detail: Option<Detail>,

    pub nets: Vec<Net>,

    pub procs: Procs,

    last: Option<Instant>,
    decay_tau: f64,
}

impl App {
    pub fn new() -> Self {
        let model = sys::cpu_model();
        let st = sys::read_stat();
        let threads = st.as_ref().map(|s| s.cores.iter().flatten().count()).unwrap_or(1).max(1);
        let ncores = st.as_ref().map(|s| s.cores.len()).unwrap_or(0);
        let sensor = sys::find_temp_sensor();
        App {
            host: sys::hostname(),
            cpu_model: model,
            threads,
            prev_stat: None,
            share: CpuShare::default(),
            cpu_bars: [Damped::default(); 5],
            cores: vec![Damped::default(); ncores],
            cpu_hist: History::default(),
            ctxt_per_s: 0.0,
            intr_per_s: 0.0,
            running: 0,
            blocked: 0,
            load: [0.0; 3],
            kthreads: 0,
            uptime_s: 0.0,
            temp_crit_c: sensor.as_ref().map(|s| s.crit_c).unwrap_or(100.0),
            temp_sensor: sensor,
            temp_c: None,
            temp_bar: Damped::default(),
            freq_mhz: None,
            freq_max_mhz: None,
            freq_bar: Damped::default(),
            mem: Mem::default(),
            used_ends: [Damped::default(); 4],
            arc_ends: [Damped::default(); 5],
            swap_bar: Damped::default(),
            arc_hit: None,
            arc_miss_per_s: 0.0,
            arc_miss_hist: History::default(),
            prev_arc: None,
            disks: Vec::new(),
            prev_io: HashMap::new(),
            prev_objset: HashMap::new(),
            prev_streams: HashMap::new(),
            cpu_limit_w: None,
            rapl: Rapl::discover(),
            cpu_watts: None,
            watts_bar: Damped::default(),
            battery: power::battery(),
            own_container: sys::own_container(),
            detail: None,
            zfs: sys::Zfs::new(),
            nets: Vec::new(),
            procs: Procs::new(),
            last: None,
            decay_tau: damping_tau(DEFAULT_DAMPING_S),
        }
    }

    pub fn set_damping(&mut self, seconds: f64) {
        self.decay_tau = damping_tau(seconds);
    }

    pub fn temp_label(&self) -> Option<&str> {
        self.temp_sensor.as_ref().map(|s| s.label.as_str())
    }

    /// Every figure is a rate over the time since the last sample. After a
    /// pause the first one would average the whole pause, so start afresh.
    pub fn reset_rates(&mut self) {
        self.prev_stat = None;
        self.prev_arc = None;
        self.prev_io.clear();
        self.prev_objset.clear();
        self.prev_streams.clear();
        self.last = None;
        self.procs.reset_rates();
        for n in self.nets.iter_mut() {
            n.rx_total = 0;
            n.tx_total = 0;
        }
    }

    /// Takes one sample of everything except processes, which are scanned
    /// separately and more slowly: see `scan_procs`.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let dt = self.last.map(|l| now.duration_since(l).as_secs_f64()).filter(|d| *d > 0.0);
        self.last = Some(now);

        // CPU.
        if let Some(st) = sys::read_stat() {
            if let (Some(prev), Some(dt)) = (&self.prev_stat, dt) {
                let s = sys::share(&prev.total, &st.total);
                self.share = s;
                for (b, v) in self.cpu_bars.iter_mut().zip([s.busy, s.user, s.system, s.iowait, s.steal]) {
                    b.raw = v;
                }
                if self.cores.len() < st.cores.len() {
                    self.cores.resize(st.cores.len(), Damped::default());
                }
                for (i, cur) in st.cores.iter().enumerate() {
                    let v = match (prev.cores.get(i).copied().flatten(), cur) {
                        (Some(p), Some(c)) => sys::share(&p, c).busy,
                        _ => 0.0,
                    };
                    self.cores[i].raw = v;
                }
                self.ctxt_per_s = st.ctxt.saturating_sub(prev.ctxt) as f64 / dt;
                self.intr_per_s = st.intr.saturating_sub(prev.intr) as f64 / dt;
                self.cpu_hist.add(s.busy, dt);
            }
            self.running = st.running;
            self.blocked = st.blocked;
            self.threads = st.cores.iter().flatten().count().max(1);
            self.prev_stat = Some(st);
        }
        let (load, kthreads) = sys::loadavg();
        self.load = load;
        self.kthreads = kthreads;
        self.uptime_s = sys::uptime_s();

        self.temp_c = self.temp_sensor.as_ref().and_then(sys::read_temp);
        if let Some(t) = self.temp_c {
            self.temp_bar.raw = (t / self.temp_crit_c * 100.0).clamp(0.0, 100.0);
        }
        if let Some(r) = self.rapl.as_mut() {
            self.cpu_watts = r.sample();
            self.cpu_limit_w = r.limit_w;
            if let (Some(w), Some(l)) = (self.cpu_watts, r.limit_w) {
                self.watts_bar.raw = (w / l * 100.0).clamp(0.0, 100.0);
            }
        }
        self.battery = power::battery();

        let (f, fmax) = sys::cpu_freq(self.cores.len());
        self.freq_mhz = f;
        self.freq_max_mhz = fmax;
        if let (Some(f), Some(m)) = (f, fmax) {
            self.freq_bar.raw = (f / m * 100.0).clamp(0.0, 100.0);
        }

        // Memory.
        self.mem = sys::read_mem();
        let m = &self.mem;
        let pct = |a: u64, b: u64| if b > 0 { (a as f64 / b as f64 * 100.0).clamp(0.0, 100.0) } else { 0.0 };
        let (rest, cache, arc) = m.in_use_split();
        let dirty = m.arc.map_or(0, |a| a.dirty).min(arc);
        set_ends(&mut self.used_ends, &[rest, cache, arc - dirty, dirty], m.total);
        if let Some(a) = m.arc {
            set_ends(&mut self.arc_ends, &a.parts(), a.max);
        }
        self.swap_bar.raw = pct(m.swap_used(), m.swap_total);

        // ARC hit rate and misses: rates from the lifetime counters. The
        // counters only rise, so a fall means the module was reloaded and
        // this interval is skipped.
        if let Some(a) = self.mem.arc {
            if let (Some((h0, m0)), Some(dt)) = (self.prev_arc, dt) {
                if a.hits >= h0 && a.misses >= m0 {
                    let (dh, dm) = (a.hits - h0, a.misses - m0);
                    self.arc_miss_per_s = dm as f64 / dt;
                    self.arc_hit = (dh + dm > 0).then(|| dh as f64 / (dh + dm) as f64 * 100.0);
                    self.arc_miss_hist.add(self.arc_miss_per_s, dt);
                }
            }
            self.prev_arc = Some((a.hits, a.misses));
        }

        // Disks: the list is re-read every sample, since mounts come and go;
        // each mount keeps its damped bar across re-reads.
        let io = sys::read_diskstats();
        // Logical ZFS I/O per pool: each objset's change since the last
        // sample, for objsets present both times. A counter that fell (the
        // dataset was mounted again) counts as no I/O for that interval.
        let objset = if self.zfs.is_some() { sys::read_objset_io() } else { HashMap::new() };
        // (read, write) bytes per second, by pool name.
        let mut logical: HashMap<String, (f64, f64)> = HashMap::new();
        if let Some(dt) = dt {
            for (key, cur) in &objset {
                if let Some(prev) = self.prev_objset.get(key) {
                    let e = logical.entry(cur.pool.clone()).or_default();
                    e.0 += cur.read_b.saturating_sub(prev.read_b) as f64 / dt;
                    e.1 += cur.write_b.saturating_sub(prev.write_b) as f64 / dt;
                }
            }
        }
        // `zfs send` and `zfs receive` work below the datasets, so the
        // objsets miss them: add each one's stream bytes since the last
        // sample, a send's as reads of its pool, a receive's as writes. One
        // that started since then moved all of its bytes in this interval.
        let streams = if self.zfs.is_some() { sys::read_zfs_streams() } else { HashMap::new() };
        if let Some(dt) = dt {
            for (pid, cur) in &streams {
                let before = self.prev_streams.get(pid).map_or(0, |p| p.stream_b);
                let rate = cur.stream_b.saturating_sub(before) as f64 / dt;
                let e = logical.entry(cur.pool.clone()).or_default();
                match cur.dir {
                    sys::Direction::Send => e.0 += rate,
                    sys::Direction::Receive => e.1 += rate,
                }
            }
        }
        self.prev_streams = streams;
        let mut disks = Vec::new();
        let mut old = std::mem::take(&mut self.disks);
        let mut mounts = sys::read_mounts();
        if let Some(z) = self.zfs.as_mut() {
            mounts.extend(z.mounts());
        }
        for mount in mounts {
            let mut busy_hist = old
                .iter_mut()
                .find(|d| d.mount.path == mount.path)
                .map(|d| std::mem::take(&mut d.busy_hist))
                .unwrap_or_default();
            // Summed over the devices underneath; busy is the busiest of
            // them, since one saturated disk holds up the whole pool.
            let (mut r, mut w, mut busy): (Option<f64>, Option<f64>, Option<f64>) = (None, None, None);
            for dev in &mount.devices {
                if let (Some(cur), Some(prev), Some(dt)) = (io.get(dev), self.prev_io.get(dev), dt) {
                    *r.get_or_insert(0.0) += cur.read_b.saturating_sub(prev.read_b) as f64 / dt;
                    *w.get_or_insert(0.0) += cur.write_b.saturating_sub(prev.write_b) as f64 / dt;
                    let b = (cur.busy_ms.saturating_sub(prev.busy_ms) as f64 / 10.0 / dt).clamp(0.0, 100.0);
                    busy = Some(busy.map_or(b, |x: f64| x.max(b)));
                }
            }
            if let (Some(b), Some(dt)) = (busy, dt) {
                busy_hist.add(b, dt);
            }
            let lg = (mount.fstype == "zpool").then(|| logical.get(&mount.path).copied()).flatten();
            let (logical_read_bps, logical_write_bps) = (lg.map(|l| l.0), lg.map(|l| l.1));
            disks.push(Disk {
                mount,
                busy_hist,
                read_bps: r,
                write_bps: w,
                busy_pct: busy,
                logical_read_bps,
                logical_write_bps,
            });
        }
        self.disks = disks;
        self.prev_io = io;
        self.prev_objset = objset;

        // Network.
        let mut seen = Vec::new();
        for (name, rx, tx) in sys::read_netdev() {
            if name == "lo" {
                continue;
            }
            seen.push(name.clone());
            let n = match self.nets.iter_mut().position(|n| n.name == name) {
                Some(i) => &mut self.nets[i],
                None => {
                    self.nets.push(Net {
                        physical: sys::is_physical(&name),
                        speed_mbit: None,
                        name,
                        rx_bps: 0.0,
                        tx_bps: 0.0,
                        rx_total: 0,
                        tx_total: 0,
                        rx_hist: History::default(),
                        tx_hist: History::default(),
                    });
                    self.nets.last_mut().unwrap()
                }
            };
            if let Some(dt) = dt.filter(|_| n.rx_total > 0 || n.tx_total > 0) {
                // A counter that went backwards was reset (driver reload);
                // that interval is read as zero rather than as a huge spike.
                n.rx_bps = rx.saturating_sub(n.rx_total) as f64 / dt;
                n.tx_bps = tx.saturating_sub(n.tx_total) as f64 / dt;
                n.rx_hist.add(n.rx_bps, dt);
                n.tx_hist.add(n.tx_bps, dt);
            }
            n.rx_total = rx;
            n.tx_total = tx;
            n.speed_mbit = sys::link_speed(&n.name);
        }
        self.nets.retain(|n| seen.contains(&n.name));

        // Each Proxmox guest's traffic, from its tap or veth interfaces on
        // the host, turned round to the guest's side: what the host sends
        // down the interface is what the guest receives.
        let mut guest_net: HashMap<String, (f64, f64)> = HashMap::new();
        for n in &self.nets {
            if let Some(guest) = sys::guest_iface(&n.name) {
                let e = guest_net.entry(guest).or_default();
                e.0 += n.tx_bps;
                e.1 += n.rx_bps;
            }
        }
        self.procs.guest_net = guest_net;
    }

    pub fn scan_procs(&mut self) {
        self.procs.scan(self.mem.total);
        if let Some(d) = self.detail.as_mut() {
            d.update(&self.procs.list);
        }
    }

    pub fn open_detail(&mut self, pid: i32) {
        if let Some(p) = self.procs.list.iter().find(|p| p.pid == pid) {
            self.detail = Some(Detail::new(p, &self.procs.list));
        }
    }

    /// Advances the damped values toward the latest sample. Called every
    /// frame; returns whether any bar is still moving.
    pub fn animate(&mut self, dt: f64) -> bool {
        let decay = self.decay_tau;
        let attack = decay / ATTACK_RATIO;
        let mut moving = false;
        for d in self.all_damped() {
            moving |= d.glide(dt, attack, decay);
        }
        moving
    }

    /// Puts every damped value on its target at once.
    pub fn snap(&mut self) {
        for d in self.all_damped() {
            d.shown = d.raw;
        }
    }

    /// What the animated bars would show, reduced to eighth-cells. Two frames
    /// with the same signature differ on screen only in what the sample
    /// changed, and between samples only the damped bars move — so a gliding
    /// frame that leaves this unchanged is not drawn. Bar lengths are
    /// estimated from the terminal width, generously, so the estimate errs
    /// towards drawing.
    pub fn motion_signature(&self, width: u16) -> Vec<i64> {
        let w = width as f64;
        // Beside the core grid, the main bars get about half the width; on a
        // narrow terminal, all of it. Core bars are a fraction of the grid.
        let main = if width >= 110 { w * 0.55 - 25.0 } else { w - 25.0 }.max(8.0);
        let core = (w * 0.45 / 2.0).max(4.0);
        let step = |d: &Damped, cells: f64| (d.shown / 100.0 * cells * 8.0).round() as i64;
        self.cpu_bars
            .iter()
            .chain([&self.temp_bar, &self.freq_bar, &self.watts_bar])
            .chain(self.used_ends.iter())
            .chain(self.arc_ends.iter())
            .chain([&self.swap_bar])
            .map(|d| step(d, main))
            .chain(self.cores.iter().map(|d| step(d, core)))
            .collect()
    }

    fn all_damped(&mut self) -> impl Iterator<Item = &mut Damped> {
        self.cpu_bars
            .iter_mut()
            .chain(self.cores.iter_mut())
            .chain(std::iter::once(&mut self.temp_bar))
            .chain(std::iter::once(&mut self.freq_bar))
            .chain(std::iter::once(&mut self.watts_bar))
            .chain(self.used_ends.iter_mut())
            .chain(self.arc_ends.iter_mut())
            .chain(std::iter::once(&mut self.swap_bar))
    }
}

/// Sets the raw ends of a stacked bar's parts from their sizes: each end is
/// the running sum so far, as % of `total`, capped at 100.
fn set_ends(ends: &mut [Damped], parts: &[u64], total: u64) {
    let mut acc = 0u64;
    for (d, &n) in ends.iter_mut().zip(parts) {
        acc += n;
        d.raw = if total > 0 { (acc as f64 / total as f64 * 100.0).min(100.0) } else { 0.0 };
    }
}

/// The part sizes a stacked bar draws, back from its (smoothed or raw) ends,
/// as % of the whole.
pub fn parts_from_ends(ends: &[Damped], smooth: bool) -> Vec<f64> {
    let mut prev = 0.0;
    ends.iter()
        .map(|d| {
            let end = d.get(smooth).max(prev);
            let part = end - prev;
            prev = end;
            part
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_ends_round_trip_and_never_cross() {
        let mut ends = [Damped::default(); 3];
        set_ends(&mut ends, &[10, 30, 60], 200);
        let raw: Vec<f64> = ends.iter().map(|d| d.raw).collect();
        assert_eq!(raw, vec![5.0, 20.0, 50.0]);
        assert_eq!(parts_from_ends(&ends, false), vec![5.0, 15.0, 30.0]);
        // Memory moves from the second part to the first: the first end rises
        // (fast attack) while the last stays put. Mid-glide the parts still
        // add up to no more than the whole bar.
        for d in ends.iter_mut() {
            d.shown = d.raw;
        }
        set_ends(&mut ends, &[40, 0, 60], 200);
        for d in ends.iter_mut() {
            d.glide(0.05, 0.1, 0.5);
        }
        let p = parts_from_ends(&ends, true);
        assert!(p.iter().all(|x| *x >= 0.0));
        assert!((p.iter().sum::<f64>() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn history_is_one_column_per_second() {
        let mut h = History::default();
        for _ in 0..10 {
            h.add(50.0, 0.25);
        }
        // 2.5 s sampled: two whole columns, half a second carried.
        assert_eq!(h.ring.len(), 2);
        h.add(50.0, 0.5);
        assert_eq!(h.ring.len(), 3);
        assert!(h.ring.iter().all(|v| (*v - 50.0).abs() < 1e-9));
    }

    /// The columns `samples` (value, seconds) produce.
    fn columns(samples: &[(f64, f64)]) -> Vec<f64> {
        let mut h = History::default();
        for &(v, dt) in samples {
            h.add(v, dt);
        }
        h.ring.iter().copied().collect()
    }

    fn assert_columns(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-9, "{got:?} vs {want:?}");
        }
    }

    #[test]
    fn history_splits_a_sample_at_the_second_boundary() {
        // Each second holds 250 ms of the 100% sample.
        assert_columns(&columns(&[(0.0, 0.75), (100.0, 0.5), (0.0, 0.75)]), &[25.0, 25.0]);
    }

    #[test]
    fn history_leaves_no_tail_after_a_spike() {
        // A one-second spike 50 ms out of step with the columns: 50 ms of it
        // in one column, 950 ms in the next, then nothing.
        let mut s = vec![(0.0, 0.95), (100.0, 1.0)];
        s.extend([(0.0, 1.0); 4]);
        assert_columns(&columns(&s), &[5.0, 95.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn history_spreads_a_long_sample_over_its_seconds() {
        assert_columns(&columns(&[(0.0, 0.75), (100.0, 2.5), (0.0, 0.75)]), &[25.0, 100.0, 100.0, 25.0]);
    }

    #[test]
    fn damping_is_quick_up_and_slow_down() {
        let tau = damping_tau(DEFAULT_DAMPING_S);
        let mut d = Damped { raw: 100.0, shown: 0.0 };
        d.glide(0.5, tau / ATTACK_RATIO, tau);
        let up = d.shown;
        let mut e = Damped { raw: 0.0, shown: 100.0 };
        e.glide(0.5, tau / ATTACK_RATIO, tau);
        assert!(up > 100.0 - e.shown);
    }
}
