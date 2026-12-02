//! Frame pacing as the console does it (facts note, section 4), as a pure state machine over a
//! tick clock so it is tested on every platform. The frame interval is a grid of origins `length`
//! apart, each at the title's offset into its interval; each origin hands out a new frame pipeline
//! token. A frame may take `period` intervals from its origin to the screen, and the next origin
//! is held back while a presented frame that should be on screen by then hasn't flipped.

use std::collections::VecDeque;

pub const ORIGIN: usize = 0;
pub const VBLANK: usize = 1;
pub const FLIP: usize = 2;
pub const EVENTS: usize = 3;

/// Until a title sets one: 60 Hz, one interval from origin to display.
pub const DEFAULT_LENGTH_US: u32 = 16_667;
const MAX_PERIOD: u32 = 4;
/// Frames of statistics the console keeps.
pub const HISTORY: usize = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval {
    pub length_us: u32,
    pub period: u32,
    pub flags: u32,
}

/// What happened to one token, in ticks; 0 is "not yet".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameRecord {
    pub token: u64,
    /// Its place on the origin grid.
    pub index: u64,
    pub origin: u64,
    pub wait_call: u64,
    pub wait_return: u64,
    pub present_call: u64,
    pub present_return: u64,
    pub flip: u64,
    pub dropped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub offset_us: u32,
    pub enabled: bool,
}

pub struct Pacer {
    freq: u64,
    epoch: u64,
    /// The grid index at `epoch`: indices keep counting across interval changes, so frames on
    /// their way keep their place.
    base: u64,
    interval: Interval,
    /// A change after the first waits for the next flip, as on the console.
    pending: Option<Interval>,
    applied_once: bool,
    schedules: [Schedule; EVENTS],
    /// The grid index of the next origin.
    next_origin: u64,
    refresh: u64,
    next_vblank: u64,
    last_token: u64,
    /// Fired and not yet taken by a wait, per event.
    signalled: [bool; EVENTS],
    fired: [u64; EVENTS],
    /// Presented and not yet flipped, oldest first.
    on_the_way: VecDeque<u64>,
    history: VecDeque<FrameRecord>,
}

impl Pacer {
    pub fn new(freq: u64, now: u64) -> Pacer {
        let refresh = freq * u64::from(DEFAULT_LENGTH_US) / 1_000_000;
        let on = Schedule { offset_us: 0, enabled: true };
        Pacer {
            freq,
            epoch: now,
            base: 1,
            interval: Interval { length_us: DEFAULT_LENGTH_US, period: 1, flags: 0 },
            pending: None,
            applied_once: false,
            schedules: [on; EVENTS],
            next_origin: 1,
            refresh,
            next_vblank: now + refresh,
            last_token: 0,
            signalled: [false; EVENTS],
            fired: [0; EVENTS],
            on_the_way: VecDeque::new(),
            history: VecDeque::new(),
        }
    }

    fn ticks(&self, us: u32) -> u64 {
        self.freq * u64::from(us) / 1_000_000
    }

    pub fn interval(&self) -> Interval {
        self.interval
    }

    pub fn last_token(&self) -> u64 {
        self.last_token
    }

    /// `SetFrameIntervalX`: false for what the console refuses.
    pub fn set_interval(&mut self, now: u64, length_us: u32, period: u32, flags: u32) -> bool {
        if length_us == 0 || !(1..=MAX_PERIOD).contains(&period) {
            return false;
        }
        let i = Interval { length_us, period, flags };
        if self.applied_once {
            self.pending = Some(i);
        } else {
            self.apply(now, i);
        }
        true
    }

    fn apply(&mut self, now: u64, i: Interval) {
        self.interval = i;
        self.applied_once = true;
        self.epoch = now;
        self.base = self.next_origin;
    }

    /// `ScheduleFrameEventX` for one event type.
    pub fn schedule(&mut self, event: usize, offset_us: u32, enabled: bool) {
        self.schedules[event] = Schedule { offset_us: offset_us % self.interval.length_us, enabled };
    }

    pub fn set_refresh(&mut self, now: u64, hz: f32) {
        if hz > 1.0 {
            self.refresh = (self.freq as f64 / f64::from(hz)) as u64;
            self.next_vblank = now + self.refresh;
        }
    }

    fn length(&self) -> u64 {
        self.ticks(self.interval.length_us).max(1)
    }

    /// When origin `index` is due: the end of interval `index - 1` plus the title's offset.
    fn origin_due(&self, index: u64) -> u64 {
        self.epoch + index.saturating_sub(self.base) * self.length() + self.ticks(self.schedules[ORIGIN].offset_us)
    }

    fn record(&mut self, token: u64) -> Option<&mut FrameRecord> {
        self.history.iter_mut().find(|r| r.token == token)
    }

    /// Whether the next origin waits for a late frame: one presented, due on screen before it,
    /// and not flipped.
    pub fn held(&self) -> bool {
        let period = u64::from(self.interval.period);
        self.on_the_way
            .front()
            .and_then(|t| self.history.iter().find(|r| r.token == *t))
            .is_some_and(|r| r.index + period <= self.next_origin)
    }

    /// When [`Pacer::tick`] next has something to do.
    pub fn next_deadline(&self) -> u64 {
        if self.held() { self.next_vblank } else { self.next_vblank.min(self.origin_due(self.next_origin)) }
    }

    /// Fires what is due at `now`.
    pub fn tick(&mut self, now: u64) -> [bool; EVENTS] {
        let mut out = [false; EVENTS];
        if now >= self.next_vblank {
            let r = self.refresh.max(1);
            self.next_vblank += ((now - self.next_vblank) / r + 1) * r;
            out[VBLANK] = self.fire(VBLANK);
        }
        if !self.held() && now >= self.origin_due(self.next_origin) {
            let offset = self.ticks(self.schedules[ORIGIN].offset_us);
            let current = self.base + now.saturating_sub(self.epoch + offset) / self.length();
            let index = current.max(self.next_origin);
            self.next_origin = index + 1;
            if self.fire(ORIGIN) {
                out[ORIGIN] = true;
                self.issue(now, index);
            }
        }
        out
    }

    fn fire(&mut self, event: usize) -> bool {
        if !self.schedules[event].enabled {
            return false;
        }
        self.signalled[event] = true;
        self.fired[event] += 1;
        true
    }

    fn issue(&mut self, now: u64, index: u64) -> u64 {
        self.last_token += 1;
        self.history.push_back(FrameRecord { token: self.last_token, index, origin: now, ..Default::default() });
        while self.history.len() > HISTORY {
            self.history.pop_front();
        }
        self.last_token
    }

    /// A wait on `event` takes its signal if one is there: the origin's token (the latest), or the
    /// count of times a vblank or flip has fired.
    pub fn take(&mut self, event: usize, called: u64, now: u64) -> Option<u64> {
        if !std::mem::take(&mut self.signalled[event]) {
            return None;
        }
        if event != ORIGIN {
            return Some(self.fired[event]);
        }
        let token = self.last_token;
        if let Some(r) = self.record(token) {
            r.wait_call = called;
            r.wait_return = now;
        }
        Some(token)
    }

    /// A timed-out origin wait that asked for a token anyway: the frame starts early, in the
    /// current interval.
    pub fn early_token(&mut self, called: u64, now: u64) -> u64 {
        let index = self.next_origin - 1;
        let token = self.issue(now, index);
        if let Some(r) = self.record(token) {
            r.wait_call = called;
            r.wait_return = now;
        }
        token
    }

    /// `PresentX` of `token`.
    pub fn presented(&mut self, token: u64, called: u64, now: u64) {
        if let Some(r) = self.record(token) {
            r.present_call = called;
            r.present_return = now;
        }
        if token != 0 && !self.on_the_way.contains(&token) {
            self.on_the_way.push_back(token);
        }
    }

    /// The host showed `token`'s frame: it and every earlier one are off the way (those never
    /// shown are dropped), the flip event fires, and an interval change waiting for it applies.
    pub fn flipped(&mut self, token: u64, now: u64) -> bool {
        while self.on_the_way.front().is_some_and(|t| *t <= token) {
            let t = self.on_the_way.pop_front().unwrap_or_default();
            if let Some(r) = self.record(t) {
                if t == token {
                    r.flip = now;
                } else {
                    r.dropped = true;
                }
            }
        }
        let fired = self.fire(FLIP);
        if let Some(i) = self.pending.take() {
            self.apply(now, i);
        }
        fired
    }

    pub fn frame(&self, token: u64) -> Option<FrameRecord> {
        self.history.iter().find(|r| r.token == token).copied()
    }

    /// `GetFrameStatisticsX`'s entries for `token` of the `types` asked for, each as the console's
    /// 56-byte entry: its type, then its statistics at +8.
    pub fn statistics(&self, token: u64, types: u32) -> Vec<[u64; 7]> {
        let Some(r) = self.frame(token) else { return Vec::new() };
        let i = self.interval;
        let mut out = Vec::new();
        let mut add = |kind: u32, body: [u64; 6]| {
            if types & kind != 0 {
                let mut e = [0; 7];
                e[0] = u64::from(kind);
                e[1..].copy_from_slice(&body);
                out.push(e);
            }
        };
        add(STATS_INTERVAL, [u64::from(i.length_us) | u64::from(i.period) << 32, u64::from(i.flags), 0, 0, 0, 0]);
        let pending = u64::from(r.wait_return == 0);
        add(STATS_EVENT, [ORIGIN as u64, r.wait_call, r.origin, r.wait_return, u64::from(self.schedules[ORIGIN].offset_us), pending]);
        if r.present_call != 0 {
            let queued = self.on_the_way.len() as u64;
            add(
                STATS_PRESENT,
                [1 << 8 | 1 << 16, r.present_call, r.present_return, r.present_return, 0, queued | 1 << 16 | u64::from(r.dropped) << 32],
            );
        }
        if r.flip != 0 {
            add(STATS_DISPLAY, [0, r.flip, r.flip, 0, 0, 0]);
        }
        out
    }
}

pub const STATS_INTERVAL: u32 = 0x1;
pub const STATS_EVENT: u32 = 0x2;
pub const STATS_PRESENT: u32 = 0x1000;
pub const STATS_DISPLAY: u32 = 0x10000;

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1000;

    /// Runs the clock to `until` in steps of whatever is due, collecting origins.
    fn run(p: &mut Pacer, from: u64, until: u64) -> Vec<(u64, u64)> {
        let mut now = from;
        let mut origins = Vec::new();
        loop {
            let next = p.next_deadline().max(now);
            if next > until {
                return origins;
            }
            now = next;
            if p.tick(now)[ORIGIN] {
                origins.push((now, p.take(ORIGIN, now, now).unwrap()));
            }
        }
    }

    #[test]
    fn origins_fire_on_the_titles_grid_with_a_new_token_each() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 33_333, 1, 0));
        p.schedule(ORIGIN, 2_000, true);
        let o = run(&mut p, 0, 100 * MS);
        assert_eq!(o, vec![(2_000, 1), (35_333, 2), (68_666, 3)]);
    }

    #[test]
    fn a_wait_takes_one_signal_and_a_missed_origin_is_skipped_not_queued() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 10_000, 1, 0));
        assert!(p.tick(0)[ORIGIN], "the first origin is at the interval's start");
        assert_eq!(p.take(ORIGIN, 0, 0), Some(1));
        assert!(p.tick(35_000)[ORIGIN]);
        assert_eq!(p.take(ORIGIN, 35_000, 35_000), Some(2), "one token for the missed origins");
        assert_eq!(p.frame(2).unwrap().index, 4, "the token is the current interval's");
        assert_eq!(p.take(ORIGIN, 35_000, 35_000), None, "a signal is taken once");
        assert_eq!(p.next_deadline().min(p.origin_due(p.next_origin)), 40_000, "the next origin is back on the grid");
    }

    #[test]
    fn a_late_frame_holds_the_next_origin_until_it_flips() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 10_000, 2, 0));
        p.set_refresh(0, 1.5);
        assert!(p.tick(0)[ORIGIN]);
        let t1 = p.take(ORIGIN, 0, 0).unwrap();
        p.presented(t1, 1, 2);
        assert!(p.tick(10_000)[ORIGIN], "within the period the next origin comes");
        let t2 = p.take(ORIGIN, 10_000, 10_000).unwrap();
        assert!(p.held(), "frame 1 is due on screen by origin 3");
        assert!(!p.tick(20_000)[ORIGIN]);
        assert!(!p.tick(25_000)[ORIGIN]);
        p.flipped(t1, 26_000);
        assert!(p.tick(26_000)[ORIGIN], "the held origin fires once the late frame flips");
        assert_eq!(p.take(ORIGIN, 26_000, 26_000), Some(t2 + 1));
        assert_eq!(p.frame(t1).unwrap().flip, 26_000);
    }

    #[test]
    fn an_unpresented_token_never_holds_and_a_flip_drops_older_frames() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 10_000, 1, 0));
        for t in [0, 10_000, 20_000] {
            assert!(p.tick(t)[ORIGIN]);
        }
        p.presented(2, 21_000, 21_000);
        p.presented(3, 22_000, 22_000);
        p.flipped(3, 25_000);
        assert!(p.frame(2).unwrap().dropped);
        assert_eq!(p.frame(3).unwrap().flip, 25_000);
        assert!(!p.held());
        assert!(p.tick(30_000)[ORIGIN]);
    }

    #[test]
    fn interval_changes_after_the_first_wait_for_a_flip() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(!p.set_interval(0, 16_667, 5, 0), "period is 1 to 4");
        assert!(p.set_interval(0, 16_667, 1, 0));
        assert!(p.set_interval(1_000, 33_333, 2, 0));
        assert_eq!(p.interval().length_us, 16_667);
        p.flipped(0, 5_000);
        assert_eq!(p.interval(), Interval { length_us: 33_333, period: 2, flags: 0 });
        assert_eq!(p.origin_due(p.next_origin), 5_000, "the grid restarts at the flip");
    }

    #[test]
    fn a_disabled_event_never_signals_and_early_tokens_keep_counting() {
        let mut p = Pacer::new(1_000_000, 0);
        p.schedule(ORIGIN, 0, false);
        let fired = p.tick(20_000);
        assert!(!fired[ORIGIN] && fired[VBLANK]);
        assert_eq!(p.take(ORIGIN, 0, 0), None);
        assert_eq!(p.early_token(20_000, 21_000), 1);
        assert_eq!(p.frame(1).unwrap().wait_return, 21_000);
        assert_eq!(p.take(VBLANK, 0, 0), Some(1));
    }

    #[test]
    fn a_frame_from_after_missed_origins_gets_its_full_period() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 10_000, 2, 0));
        assert!(p.tick(0)[ORIGIN]);
        assert!(p.tick(35_000)[ORIGIN]);
        let t = p.take(ORIGIN, 35_000, 35_000).unwrap();
        p.presented(t, 36_000, 36_000);
        assert!(!p.held());
        assert!(p.tick(40_000)[ORIGIN], "one interval later the next frame may start");
        assert!(p.held(), "two intervals after its origin the late frame holds the next");
    }

    #[test]
    fn frames_on_their_way_keep_their_period_across_an_interval_change() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 10_000, 1, 0));
        assert!(p.tick(0)[ORIGIN]);
        p.presented(1, 1, 1);
        p.flipped(1, 5_000);
        assert!(p.tick(10_000)[ORIGIN]);
        assert!(p.tick(20_000)[ORIGIN]);
        p.presented(2, 11_000, 11_000);
        p.presented(3, 21_000, 21_000);
        assert!(p.set_interval(22_000, 20_000, 1, 0), "applies at the next flip");
        p.flipped(2, 25_000);
        assert_eq!(p.interval().length_us, 20_000);
        assert!(p.held(), "frame 3 is still due before the next origin on the new grid");
        assert!(!p.tick(60_000)[ORIGIN]);
        p.flipped(3, 61_000);
        assert!(p.tick(61_000)[ORIGIN]);
        assert!(p.frame(4).unwrap().index > p.frame(3).unwrap().index, "indices keep counting");
    }

    #[test]
    fn statistics_follow_a_frame_through_the_screen() {
        let mut p = Pacer::new(1_000_000, 0);
        assert!(p.set_interval(0, 33_333, 2, 0));
        assert!(p.tick(0)[ORIGIN]);
        let t = p.take(ORIGIN, 0, 5).unwrap();
        assert_eq!(p.statistics(t, STATS_PRESENT | STATS_DISPLAY), Vec::<[u64; 7]>::new(), "not presented yet");
        p.presented(t, 20, 21);
        p.flipped(t, 40);
        let all = p.statistics(t, 0xffff_ffff);
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], [1, 33_333 | 2 << 32, 0, 0, 0, 0, 0]);
        assert_eq!(all[1], [2, 0, 0, 0, 5, 0, 0]);
        assert_eq!(all[2][2], 20);
        assert_eq!(all[3], [0x10000, 0, 40, 40, 0, 0, 0]);
        assert!(p.statistics(99, 0xffff_ffff).is_empty());
    }
}
