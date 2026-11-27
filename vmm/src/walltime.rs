//! Where a run's host wall time goes: host-side statistics for the summary
//! line, like the exact-stop counts. Nothing here is guest-visible or in the
//! trace.
//!
//! The run loop charges each stretch of host time to what it was spent on:
//! the guest running freely inside KVM_RUN, single-stepping to an exact stop
//! and handling it, handling a guest-caused exit (by device) or a return from
//! KVM_RUN for a host reason, or saving a snapshot. Start-up and the end of
//! the run are timed apart.

use std::time::{Duration, Instant};

/// What a guest-caused exit was for, as the accounting groups them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitClass {
    /// A read of the seedvm clock.
    Clock,
    /// Arming or cancelling the seedvm timer.
    Timer,
    Pic,
    /// Writes to the seedvm console.
    Console,
    Cmos,
    PowerOff,
    /// The disk's virtio-mmio registers.
    Virtio,
    Hlt,
    /// The interrupt window opened.
    Window,
    Msr,
}

const CLASSES: [(ExitClass, &str); 10] = [
    (ExitClass::Clock, "clock"),
    (ExitClass::Timer, "timer"),
    (ExitClass::Pic, "pic"),
    (ExitClass::Console, "console"),
    (ExitClass::Cmos, "cmos"),
    (ExitClass::PowerOff, "power_off"),
    (ExitClass::Virtio, "virtio"),
    (ExitClass::Hlt, "hlt"),
    (ExitClass::Window, "window"),
    (ExitClass::Msr, "msr"),
];

/// What the host was doing for a stretch of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Inside KVM_RUN with the guest running freely.
    Guest,
    /// Single-stepping toward an exact stop, and handling the stop.
    Stop,
    /// Handling a guest-caused exit while the guest runs freely.
    Exit(ExitClass),
    /// Back from KVM_RUN for a host reason: the alarm's signal, or the
    /// process being stopped and continued.
    Host,
    /// Saving a snapshot.
    Snapshot,
}

#[derive(Default)]
struct Spent {
    count: u64,
    time: Duration,
}

pub struct WallTime {
    started: Instant,
    /// Opening the disk's base image and reading its index.
    pub image: Duration,
    /// Reading and checking a snapshot's state and memory.
    pub snapshot_load: Duration,
    /// Reading, checking and decoding a snapshot's disk overlay.
    pub overlay_load: Duration,
    /// From the start of the process to the guest's first instruction.
    startup: Duration,
    last: Instant,
    guest: Duration,
    stops: Duration,
    host: Spent,
    exits: [Spent; CLASSES.len()],
    snapshots: Duration,
    /// Hashing guest memory and the disk overlay at the end.
    pub end: Duration,
}

impl WallTime {
    pub fn new() -> Self {
        let now = Instant::now();
        WallTime {
            started: now,
            image: Duration::ZERO,
            snapshot_load: Duration::ZERO,
            overlay_load: Duration::ZERO,
            startup: Duration::ZERO,
            last: now,
            guest: Duration::ZERO,
            stops: Duration::ZERO,
            host: Spent::default(),
            exits: Default::default(),
            snapshots: Duration::ZERO,
            end: Duration::ZERO,
        }
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    /// The guest is about to run for the first time.
    pub fn startup_done(&mut self) {
        self.last = Instant::now();
        self.startup = self.last - self.started;
    }

    /// Charges the host time since the last charge to `phase`; an exit or a
    /// host return also counts one.
    pub fn charge(&mut self, phase: Phase) {
        let now = Instant::now();
        let spent = now - self.last;
        self.last = now;
        match phase {
            Phase::Guest => self.guest += spent,
            Phase::Stop => self.stops += spent,
            Phase::Snapshot => self.snapshots += spent,
            Phase::Host => {
                self.host.count += 1;
                self.host.time += spent;
            }
            Phase::Exit(class) => {
                let e = &mut self.exits[CLASSES.iter().position(|(c, _)| *c == class).unwrap()];
                e.count += 1;
                e.time += spent;
            }
        }
    }

    /// Host time in exact stops so far.
    pub fn stops(&self) -> Duration {
        self.stops
    }

    /// The summary's key=value pairs. Exits are "class:count:microseconds".
    pub fn summary(&self) -> String {
        let ms = |d: Duration| d.as_millis();
        let exits_total: Duration = self.exits.iter().map(|e| e.time).sum();
        let by_class: Vec<String> = CLASSES
            .iter()
            .zip(&self.exits)
            .filter(|(_, e)| e.count > 0)
            .map(|((_, name), e)| format!("{name}:{}:{}", e.count, e.time.as_micros()))
            .collect();
        format!(
            "startup_ms={} image_index_ms={} snapshot_load_ms={} overlay_load_ms={} guest_ms={} stops_ms={} exits_ms={} \
             host_returns={}:{} snapshots_ms={} end_ms={} exit_us={}",
            ms(self.startup),
            ms(self.image),
            ms(self.snapshot_load),
            ms(self.overlay_load),
            ms(self.guest),
            ms(self.stops),
            ms(exits_total),
            self.host.count,
            self.host.time.as_micros(),
            ms(self.snapshots),
            ms(self.end),
            by_class.join(",")
        )
    }
}
