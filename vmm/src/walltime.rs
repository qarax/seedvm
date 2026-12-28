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

use crate::report::Json;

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
    /// The command's standard output and error.
    Output,
    Cmos,
    PowerOff,
    /// Reading the run description, reporting the command's status.
    Run,
    /// Taking a pause, reporting that it is over.
    Pause,
    /// A frame asking whether it passes from one node to another.
    Net,
    /// The disk's virtio-mmio registers.
    Virtio,
    Hlt,
    /// The interrupt window opened.
    Window,
    Msr,
}

const CLASSES: [(ExitClass, &str); 14] = [
    (ExitClass::Clock, "clock"),
    (ExitClass::Timer, "timer"),
    (ExitClass::Pic, "pic"),
    (ExitClass::Console, "console"),
    (ExitClass::Output, "output"),
    (ExitClass::Cmos, "cmos"),
    (ExitClass::PowerOff, "power_off"),
    (ExitClass::Run, "run"),
    (ExitClass::Pause, "pause"),
    (ExitClass::Net, "net"),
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

    /// Where the time went, for the run's result: milliseconds, and exits as
    /// count and microseconds per class.
    pub fn report(&self) -> Json {
        let ms = |d: Duration| Json::Num(d.as_millis() as u64);
        let spent = |count: u64, time: Duration| {
            Json::Obj(vec![("count", Json::Num(count)), ("us", Json::Num(time.as_micros() as u64))])
        };
        let by_class = CLASSES
            .iter()
            .zip(&self.exits)
            .filter(|(_, e)| e.count > 0)
            .map(|((_, name), e)| (*name, spent(e.count, e.time)))
            .collect();
        Json::Obj(vec![
            ("total_ms", ms(self.started.elapsed())),
            ("startup_ms", ms(self.startup)),
            ("image_index_ms", ms(self.image)),
            ("snapshot_load_ms", ms(self.snapshot_load)),
            ("overlay_load_ms", ms(self.overlay_load)),
            ("guest_ms", ms(self.guest)),
            ("stops_ms", ms(self.stops)),
            ("exits_ms", ms(self.exits.iter().map(|e| e.time).sum())),
            ("host_returns", spent(self.host.count, self.host.time)),
            ("snapshots_ms", ms(self.snapshots)),
            ("end_ms", ms(self.end)),
            ("exits", Json::Obj(by_class)),
        ])
    }
}
