//! The simulator's only source of randomness (M2 design S7).
//!
//! Implemented here instead of using the `rand` crate, so that the stream for a given seed never
//! changes when a dependency is upgraded: every saved failing seed must reproduce forever.
//! SplitMix64 expands the seed; xoshiro256** generates.

/// A probability in parts per million: `Ppm(0)` never, `Ppm(1_000_000)` always.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ppm(pub u32);

impl Ppm {
    /// Never.
    pub const NEVER: Ppm = Ppm(0);
    /// Always.
    pub const ALWAYS: Ppm = Ppm(1_000_000);

    /// A probability of `percent` %.
    pub const fn percent(percent: u32) -> Ppm {
        Ppm(percent * 10_000)
    }
}

/// A deterministic pseudo-random generator (xoshiro256**).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimRng {
    s: [u64; 4],
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl SimRng {
    /// The generator for `seed`.
    pub fn new(seed: u64) -> Self {
        let mut st = seed;
        let s = [
            splitmix64(&mut st),
            splitmix64(&mut st),
            splitmix64(&mut st),
            splitmix64(&mut st),
        ];
        SimRng { s }
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    /// A uniform number in `0..n` (`0` if `n == 0`). Unbiased (rejection sampling).
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % n);
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % n;
            }
        }
    }

    /// A uniform number in `lo..=hi` (`lo` if `hi < lo`).
    pub fn between(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        match (hi - lo).checked_add(1) {
            Some(span) => lo + self.below(span),
            None => self.next_u64(), // the full u64 range
        }
    }

    /// True with probability `p`.
    pub fn chance(&mut self, p: Ppm) -> bool {
        if p.0 == 0 {
            return false;
        }
        self.below(1_000_000) < u64::from(p.0)
    }

    /// A uniformly chosen element, or `None` if `items` is empty.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        let len = u64::try_from(items.len()).ok()?;
        let i = usize::try_from(self.below(len)).ok()?;
        items.get(i)
    }

    /// An independent generator derived from this one (consumes one draw). Used to give a
    /// component its own stream, so that its draws don't shift everyone else's.
    pub fn fork(&mut self) -> SimRng {
        SimRng::new(self.next_u64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stream for a seed must never change (S7). If this test fails, every saved seed in
    /// `regressions.txt` stops reproducing: do not "fix" it by updating the numbers.
    #[test]
    fn s7_stream_is_stable() {
        let mut r = SimRng::new(0);
        let got: Vec<u64> = (0..4).map(|_| r.next_u64()).collect();
        assert_eq!(
            got,
            vec![
                0x99EC_5F36_CB75_F2B4,
                0xBF6E_1F78_4956_452A,
                0x1A5F_849D_4933_E6E0,
                0x6AA5_94F1_262D_2D2C
            ]
        );
    }

    #[test]
    fn below_is_in_range_and_covers_it() {
        let mut r = SimRng::new(7);
        let mut seen = [false; 5];
        for _ in 0..1000 {
            let x = r.below(5);
            assert!(x < 5);
            seen[x as usize] = true;
        }
        assert!(seen.iter().all(|s| *s));
        assert_eq!(r.below(0), 0);
        assert_eq!(r.between(3, 3), 3);
    }

    #[test]
    fn chance_extremes() {
        let mut r = SimRng::new(1);
        assert!((0..100).all(|_| !r.chance(Ppm::NEVER)));
        assert!((0..100).all(|_| r.chance(Ppm::ALWAYS)));
    }

    #[test]
    fn same_seed_same_stream_and_fork_is_deterministic() {
        let (mut a, mut b) = (SimRng::new(42), SimRng::new(42));
        let (mut fa, mut fb) = (a.fork(), b.fork());
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
            assert_eq!(fa.next_u64(), fb.next_u64());
        }
    }
}
