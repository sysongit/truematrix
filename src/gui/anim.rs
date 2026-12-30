//! Small, quick animations: values that ease toward a target.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

/// An ID for an animated value.
pub fn id(v: impl Hash) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

pub struct Anims {
    values: HashMap<u64, (f32, u64)>,
    last: Option<Instant>,
    dt: f32,
    frame: u64,
    /// Something is still moving: draw another frame soon.
    pub active: bool,
    /// No animation: values jump to where they go.
    pub instant: bool,
}

impl Anims {
    pub fn new() -> Self {
        Anims {
            values: HashMap::new(),
            last: None,
            dt: 0.0,
            frame: 0,
            active: false,
            instant: false,
        }
    }

    pub fn begin_frame(&mut self) {
        let now = Instant::now();
        // After a pause, the next change starts from a normal step. Slow
        // frames take bigger steps, so animations end on time.
        self.dt = match self.last {
            Some(t) if self.active => now.duration_since(t).as_secs_f32().min(0.25),
            _ => 1.0 / 60.0,
        };
        self.last = Some(now);
        self.active = false;
        self.frame += 1;
        if self.values.len() > 2000 {
            let frame = self.frame;
            self.values.retain(|_, (_, f)| frame - *f < 600);
        }
    }

    /// The value for `id`, eased toward `target`; `speed` is how quickly
    /// (about 1/speed seconds to get most of the way). New values start at
    /// `target`.
    pub fn get(&mut self, id: u64, target: f32, speed: f32) -> f32 {
        self.get_from(id, target, target, speed)
    }

    /// Like `get`, but a new value starts at `start` (to animate in).
    pub fn get_from(&mut self, id: u64, start: f32, target: f32, speed: f32) -> f32 {
        let frame = self.frame;
        if self.instant {
            self.values.insert(id, (target, frame));
            return target;
        }
        let e = self.values.entry(id).or_insert((start, frame));
        let first = e.1 == frame && e.0 == start;
        e.1 = frame;
        if !first || start != target {
            let k = 1.0 - (-speed * self.dt).exp();
            e.0 += (target - e.0) * k;
        }
        if (target - e.0).abs() < 0.002 * target.abs().max(1.0) {
            e.0 = target;
        } else {
            self.active = true;
        }
        e.0
    }

    /// Forget a value, so it starts over next time.
    pub fn reset(&mut self, id: u64) {
        self.values.remove(&id);
    }
}
