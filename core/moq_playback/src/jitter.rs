//! A jitter buffer by LOC timestamps: each object plays a while after its capture, so that what arrives unevenly
//! plays at the sender's pace. The while adapts to how late objects arrive, by playing a little faster or slower.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use moq_loc::{LocProperties, Timescale};
use moq_wire::KeyValuePairs;
use web_time::Instant;

use crate::pacing::{Band, PacingThresholds};

/// The delay follows the latest object of the last one to two of these.
const LATENESS_WINDOW: Duration = Duration::from_secs(2);
/// The sender's clock is taken from the fastest object of the last one to two of these: it follows a clock that
/// drifts.
const CLOCK_WINDOW: Duration = Duration::from_secs(10);
/// How playback catches up with the delay it should have, by how far it is off in milliseconds: 5 % faster while it
/// has too much, 5 % slower while too little, unchanged within 1 ms.
const CATCH_UP: PacingThresholds<'static> = PacingThresholds {
    bands: &[Band { above: 1.0, factor: 0.95 }, Band { above: -1.0, factor: 1.0 }, Band { above: f32::NEG_INFINITY, factor: 1.05 }],
};

/// A jitter buffer, shared by the tracks that play in sync: a clone is the same buffer.
#[derive(Clone)]
pub struct JitterBuffer(Arc<Mutex<Clock>>);

/// What [`JitterBuffer::arrived`] makes of an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// Without timestamp, or with a Timescale of 0 that gives it no unit: it plays at once.
    Untimed,
    /// Older than `max_delay`: it is skipped.
    Late,
    /// Sent then, on the sender's clock: it plays after [`JitterBuffer::wait`].
    Sent(Duration),
}

/// Times in microseconds since `started`, on our clock.
struct Clock {
    min_delay: Duration,
    max_delay: Duration,
    started: Instant,
    /// the shortest time from capture to arrival: the sender's clock on ours
    fastest: Window<i128>,
    /// how much later than the fastest objects arrive
    lateness: Window<i128>,
    /// how long after its capture an object plays: the fastest transit plus the delay, moving toward its target
    playout: Option<i128>,
    /// the factor playback runs at, by [`CATCH_UP`]
    factor: f32,
    /// when `playout` was last moved
    moved_at: i128,
}

/// The extreme of what was noted in the current and the previous window of `length`.
struct Window<T> {
    length: Duration,
    extreme: fn(T, T) -> T,
    current: Option<T>,
    previous: Option<T>,
    since: Option<Instant>,
}

impl<T: Copy> Window<T> {
    fn new(length: Duration, extreme: fn(T, T) -> T) -> Self {
        Self { length, extreme, current: None, previous: None, since: None }
    }

    fn note(&mut self, value: T, now: Instant) {
        let elapsed = now.duration_since(*self.since.get_or_insert(now));
        if elapsed >= self.length {
            self.previous = if elapsed < 2 * self.length { self.current } else { None };
            self.current = None;
            self.since = Some(now);
        }
        self.current = Some(self.current.map_or(value, |current| (self.extreme)(current, value)));
    }

    fn get(&self) -> Option<T> {
        match (self.current, self.previous) {
            (Some(current), Some(previous)) => Some((self.extreme)(current, previous)),
            (current, previous) => current.or(previous),
        }
    }
}

fn micros(duration: Duration) -> i128 {
    duration.as_micros() as i128
}

impl JitterBuffer {
    /// Objects play at least `min_delay` after they were sent, later while they arrive later, up to `max_delay`.
    pub fn new(min_delay: Duration, max_delay: Duration) -> Self {
        let clock = Clock {
            min_delay,
            max_delay,
            started: Instant::now(),
            fastest: Window::new(CLOCK_WINDOW, i128::min),
            lateness: Window::new(LATENESS_WINDOW, i128::max),
            playout: None,
            factor: 1.0,
            moved_at: 0,
        };
        Self(Arc::new(Mutex::new(clock)))
    }

    fn clock(&self) -> MutexGuard<'_, Clock> {
        self.0.lock().unwrap()
    }

    /// An object older is skipped: the delivery timeout for the publisher.
    pub fn max_delay(&self) -> Duration {
        self.clock().max_delay
    }

    /// How long after it was sent an object plays now.
    pub fn delay(&self) -> Duration {
        let clock = self.clock();
        let delay = clock.playout.zip(clock.fastest.get()).map_or(0, |(playout, fastest)| playout - fastest);
        Duration::from_micros(delay.max(0) as u64)
    }

    /// The factor of the duration playback runs at now, below 1 faster: while the delay moves toward its target. A
    /// player that plays sound back to back, not by [`Self::wait`], stretches it by this to stay in sync.
    pub fn factor(&self) -> f32 {
        self.clock().factor
    }

    /// Notes the object of `properties` that arrived at `arrived`, by its LOC timestamp, of a track of
    /// `track_properties`. Call it once per object.
    pub fn arrived(&self, properties: &KeyValuePairs, track_properties: &KeyValuePairs, arrived: Instant) -> Arrival {
        let Some(sent) = sent(properties, track_properties) else { return Arrival::Untimed };
        let mut clock = self.clock();
        let transit = clock.micros(arrived) - micros(sent);
        clock.fastest.note(transit, arrived);
        let lateness = transit - clock.fastest.get().unwrap_or(transit);
        clock.lateness.note(lateness, arrived);
        clock.move_playout(arrived);
        if lateness > micros(clock.max_delay) { Arrival::Late } else { Arrival::Sent(sent) }
    }

    /// How long the object [`sent`](Arrival::Sent) then still waits at `now`, zero once it plays.
    pub fn wait(&self, sent: Duration, now: Instant) -> Duration {
        let mut clock = self.clock();
        clock.move_playout(now);
        let play_at = micros(sent) + clock.playout.unwrap_or_default();
        Duration::from_micros((play_at - clock.micros(now)).max(0) as u64)
    }
}

impl Clock {
    fn micros(&self, now: Instant) -> i128 {
        micros(now.duration_since(self.started))
    }

    /// Moves the playout point toward its target, as fast as [`CATCH_UP`] plays.
    fn move_playout(&mut self, now: Instant) {
        let Some(fastest) = self.fastest.get() else { return };
        let delay = self.lateness.get().unwrap_or_default().clamp(micros(self.min_delay), micros(self.max_delay));
        let target = fastest + delay;
        let now = self.micros(now);
        let elapsed = (now - self.moved_at).max(0);
        self.moved_at = now;
        let playout = self.playout.get_or_insert(target);
        self.factor = CATCH_UP.factor_for((*playout - target) as f32 / 1000.0);
        let step = (elapsed as f64 * (1.0 - f64::from(self.factor)).abs()).round() as i128;
        *playout += (target - *playout).clamp(-step, step);
    }
}

/// When an object was sent, by its LOC timestamp in the units of `Timescale::of`: on a clock of the sender.
fn sent(properties: &KeyValuePairs, track_properties: &KeyValuePairs) -> Option<Duration> {
    let properties = LocProperties::from_kvps(properties);
    let timestamp = properties.timestamp()?.0;
    let units = Timescale::of(&properties, track_properties)?;
    Some(Duration::from_micros(units.convert(timestamp, Timescale::WALL_CLOCK)))
}

#[cfg(test)]
mod tests {
    use moq_loc::{LocProperty, Timestamp};

    use super::*;

    fn buffer() -> JitterBuffer {
        JitterBuffer::new(Duration::from_millis(100), Duration::from_millis(300))
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// How long an object sent at `sent_us` and arriving `arrived_us` after the buffer started waits, `None` if late.
    fn wait_us(jitter: &JitterBuffer, sent_us: u64, arrived_us: u64) -> Option<Duration> {
        let mut properties = LocProperties::new();
        properties.push(LocProperty::Timestamp(Timestamp(sent_us)));
        let now = jitter.clock().started + Duration::from_micros(arrived_us);
        match jitter.arrived(&properties.to_kvps(), &KeyValuePairs::default(), now) {
            Arrival::Sent(sent) => Some(jitter.wait(sent, now)),
            _ => None,
        }
    }

    fn wait(jitter: &JitterBuffer, sent_ms: u64, arrived_ms: u64) -> Option<Duration> {
        wait_us(jitter, sent_ms * 1000, arrived_ms * 1000)
    }

    #[test]
    fn objects_play_at_the_senders_pace() {
        let jitter = buffer();
        // sent every 20 ms, the second arrives 30 ms late, the third 10
        assert_eq!(wait(&jitter, 1000, 5), Some(ms(100)));
        assert_eq!(wait(&jitter, 1020, 55), Some(ms(70)));
        assert_eq!(wait(&jitter, 1040, 55), Some(ms(90)));
    }

    #[test]
    fn the_delay_moves_to_a_later_object_at_five_percent_of_real_time_and_back() {
        let jitter = buffer();
        assert_eq!(wait(&jitter, 1000, 0), Some(ms(100)));
        // 150 ms late: plays at once, the delay starts to grow, playback is 5 % slower
        assert_eq!(wait(&jitter, 1020, 170), Some(Duration::ZERO));
        assert_eq!(jitter.delay(), Duration::from_micros(108_500));
        assert_eq!(jitter.factor(), 1.05);
        // a second later it is there
        assert_eq!(wait(&jitter, 2190, 1190), Some(ms(150)));
        assert_eq!(jitter.delay(), ms(150));
        // on time every 20 ms: once the late object is beyond the window, the delay shrinks back, playback is 5 % faster
        let factors: Vec<f32> = (1200..6000)
            .step_by(20)
            .map(|arrived| {
                wait(&jitter, arrived + 1000, arrived);
                jitter.factor()
            })
            .collect();
        assert!(factors.contains(&0.95));
        assert!((ms(99)..=ms(101)).contains(&jitter.delay()), "{:?}", jitter.delay());
    }

    #[test]
    fn the_delay_stays_within_its_bounds_and_an_older_object_is_skipped() {
        let jitter = buffer();
        assert_eq!(wait(&jitter, 1000, 0), Some(ms(100)));
        assert_eq!(wait(&jitter, 1020, 320), Some(Duration::ZERO));
        assert_eq!(wait(&jitter, 1040, 341), None);
        wait(&jitter, 9040, 8340);
        assert_eq!(jitter.delay(), ms(300));
    }

    #[test]
    fn tracks_of_one_buffer_play_what_was_captured_together_together() {
        let audio = buffer();
        let video = audio.clone();
        // video arrives 150 ms after the audio captured with it
        wait(&audio, 1000, 10);
        wait(&video, 1000, 160);
        // once the delay caught up, both play at the same time
        let play_at = |jitter: &JitterBuffer, arrived: u64| arrived + wait(jitter, 3000, arrived).unwrap().as_millis() as u64;
        assert_eq!(play_at(&audio, 2010), 2160);
        assert_eq!(play_at(&video, 2160), 2160);
    }

    #[test]
    fn a_drifting_sender_clock_is_followed() {
        let jitter = JitterBuffer::new(ms(30), ms(300));
        // the sender's clock runs 0.1 % slow: each object arrives 100 µs later than the one before, after a minute
        // 60 ms
        for object in 0..600 {
            assert!(wait_us(&jitter, object * 100_000, object * 100_100).is_some());
        }
        // not 60 ms late
        let delay = jitter.delay();
        assert!((ms(29)..=ms(31)).contains(&delay), "{delay:?}");
    }

    #[test]
    fn an_object_without_timestamp_plays_at_once() {
        assert_eq!(buffer().arrived(&KeyValuePairs::default(), &KeyValuePairs::default(), Instant::now()), Arrival::Untimed);
    }
}
