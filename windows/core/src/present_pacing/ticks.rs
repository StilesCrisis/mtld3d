//! Frames on a panel that refreshes on the ticks of its own clock.
//!
//! A `ProMotion` panel shows a frame on the first tick of its 240 Hz clock at
//! or after the frame reaches it, two or more ticks after the refresh before.
//! The game's clock and the panel's are not locked together (the game keeps
//! its cabinet's rate), so this is a crossing between two clock domains, done
//! the way a serial receiver samples a line:
//!
//! * **Track the other clock's phase.** Every frame shown lands on a tick,
//!   and its `presentedTime` is exact to tens of microseconds, so where the
//!   ticks fall is known from the reports, followed by a loop of low gain.
//! * **Never aim at an edge.** A frame is handed a time half a tick before
//!   the tick it is meant for. A time on a tick lands on it or the next as
//!   the frame happens to arrive, and frames alternate 3 and 5 ticks apart;
//!   a time just past the tick before lands on that one, as the panel takes
//!   a frame due up to half a millisecond after a tick on it.
//! * **Choose the tick with hysteresis.** Each frame takes the tick at the
//!   same lead over its own time as the frame before, while that lead stays
//!   within a band a tick and [`HYSTERESIS_NS`] wide. The clocks' drift moves the lead
//!   slowly across the band, and once it leaves, the next frame takes the
//!   other end: one gap a tick long or short per wrap of the drift, not one
//!   per frame.

/// How far past a tick's width the band of leads reaches.
///
/// The frames' own times are exact, so the band only has to outlast the
/// jitter of the ticks' phase as the reports place it; a target stays within
/// a tick of the first tick a frame could make.
const HYSTERESIS_NS: u64 = 250_000;

/// How late a presenter waiting for a time may wake.
const WAKE_SLACK_NS: u64 = 500_000;

/// Frames in a row shown off the ticks that show a display not of ticks.
pub(super) const OFF_TICKS_LIMIT: u32 = 3;

/// The schedule of frames on a panel of ticks.
pub(super) struct Ticks {
    /// The panel's tick (0: not a panel of ticks).
    tick_ns: u64,
    /// A tick's time, as the reports place it.
    phase_ns: u64,
    /// The last target's lead over its frame's own time (0: none chosen yet).
    lead_ns: u64,
    /// Frames in a row shown more than a quarter tick off the ticks.
    off_run: u32,
    /// The most a frame takes from its time to the screen, as the display has shown (0: unknown).
    latency_ns: u64,
}

impl Ticks {
    /// No panel of ticks.
    pub(super) const NONE: Self = Self {
        tick_ns: 0,
        phase_ns: 0,
        lead_ns: 0,
        off_run: 0,
        latency_ns: 0,
    };

    /// Ticks of `tick_ns`, one of them at `shown_ns`, which showed a frame of own time `own_ns`.
    ///
    /// The frames after it keep its lead, so the schedule takes over from
    /// the one before without moving them.
    pub(super) const fn new(tick_ns: u64, shown_ns: u64, own_ns: u64) -> Self {
        Self {
            tick_ns,
            phase_ns: shown_ns,
            lead_ns: shown_ns.saturating_sub(own_ns),
            off_run: 0,
            latency_ns: 0,
        }
    }

    /// Whether frames are scheduled on ticks.
    pub(super) const fn known(&self) -> bool {
        self.tick_ns != 0
    }

    /// The first tick at or after `t`.
    pub(super) const fn up(&self, t: u64) -> u64 {
        let tick = self.tick_ns;
        if t <= self.phase_ns {
            self.phase_ns - (self.phase_ns - t) / tick * tick
        } else {
            self.phase_ns + (t - self.phase_ns).div_ceil(tick) * tick
        }
    }

    /// The tick nearest `t`.
    const fn nearest(&self, t: u64) -> u64 {
        self.up(t.saturating_sub(self.tick_ns / 2))
    }

    /// How long before its target a frame is handed its time, the least lead a target may have.
    ///
    /// The most latency seen and a guard, so the frame reaches the panel
    /// before its tick; half a tick at the least, clear of a `ProMotion`
    /// panel's latch on the tick before. A frame's time is never before its
    /// own.
    const fn need(&self) -> u64 {
        self.latency_ns.saturating_add(self.tick_ns / 2)
    }

    /// A frame reached the panel after its tick, by itself: the latency is half a tick longer than thought.
    ///
    /// Its time had half a tick to spare before the tick; it took more.
    pub(super) const fn late(&mut self) {
        self.latency_ns = self.latency_ns.saturating_add(self.tick_ns / 2);
    }

    /// A frame reached the panel before the tick before its target: the latency is half a tick shorter than thought.
    pub(super) const fn early(&mut self) {
        self.latency_ns = self.latency_ns.saturating_sub(self.tick_ns / 2);
    }

    /// How long a frame is thought to take from its time to the panel.
    pub(super) const fn latency(&self) -> u64 {
        self.latency_ns
    }

    /// The tick for a frame of own time `own_ns`, reaching the panel no sooner than `soonest_ns`.
    ///
    /// The tick at the last frame's lead while that lead stays within the
    /// band; the first tick the least lead allows when it has left it.
    pub(super) const fn target(&self, own_ns: u64, soonest_ns: u64) -> u64 {
        let least = own_ns + self.need();
        let fresh = self.up(least);
        let chosen = if self.lead_ns == 0 {
            fresh
        } else {
            let kept = self.nearest(own_ns + self.lead_ns);
            if kept >= least && kept < least + self.tick_ns + HYSTERESIS_NS {
                kept
            } else {
                fresh
            }
        };
        // A frame committed late takes the first tick it can still reach.
        let late = self.up(soonest_ns + HYSTERESIS_NS);
        if late > chosen { late } else { chosen }
    }

    /// Whether `target_ns` is past the band for a frame of own time `own_ns`.
    pub(super) const fn behind(&self, own_ns: u64, target_ns: u64) -> bool {
        target_ns >= own_ns + self.need() + self.tick_ns + HYSTERESIS_NS
    }

    /// The frame of own time `own_ns` takes `target_ns`: later frames keep its lead.
    pub(super) const fn keep(&mut self, own_ns: u64, target_ns: u64) {
        self.lead_ns = target_ns.saturating_sub(own_ns);
    }

    /// The time handed to `presentDrawable atTime:` for the frame meant for `target_ns`.
    pub(super) const fn request(&self, target_ns: u64) -> u64 {
        target_ns.saturating_sub(self.need())
    }

    /// The last commit, `margin_ns` before it reaches the panel, that makes the tick `target_ns`.
    ///
    /// [`WAKE_SLACK_NS`] sooner, as a presenter waiting for it may wake that late.
    pub(super) const fn deadline(target_ns: u64, margin_ns: u64) -> u64 {
        target_ns.saturating_sub(HYSTERESIS_NS + margin_ns + WAKE_SLACK_NS)
    }

    /// A frame was shown at `shown_ns`: the ticks' phase follows it.
    ///
    /// An eighth of the way, so a report's jitter moves the phase little and
    /// a panel clock's drift from its nominal tick is followed. One more than
    /// a quarter tick off is not on a tick, and moves nothing; whether
    /// [`OFF_TICKS_LIMIT`] have come in a row, as on a display that starts a
    /// refresh for each frame.
    pub(super) const fn observe(&mut self, shown_ns: u64) -> bool {
        let on = self.nearest(shown_ns);
        let quarter = self.tick_ns / 4;
        if shown_ns.abs_diff(on) > quarter {
            self.off_run += 1;
            return self.off_run >= OFF_TICKS_LIMIT;
        }
        self.off_run = 0;
        self.phase_ns = if shown_ns >= on {
            on + (shown_ns - on) / 8
        } else {
            on - (on - shown_ns) / 8
        };
        false
    }

    /// A frame of own time `own_ns` was shown at `shown_ns`, held there by the frame before it.
    ///
    /// The panel shows no two frames nearer than its fastest refresh, so the
    /// frames after it are shown at least as late: they keep its lead.
    pub(super) const fn held(&mut self, own_ns: u64, shown_ns: u64) {
        let lead = shown_ns.saturating_sub(own_ns);
        if lead > self.lead_ns {
            self.lead_ns = lead;
        }
    }

    /// The tick and the lead.
    pub(super) const fn parts(&self) -> (u64, u64) {
        (self.tick_ns, self.lead_ns)
    }
}
