//! A fast hasher for the type checker's internal tables.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

/// The hasher of the checker's own tables. Their keys are types the
/// checker built, hashes of them, lengths, or addresses, none chosen by an
/// adversary, so the default SipHash buys nothing here and cost a large
/// share of checking against an imprecise schema. One multiply-rotate per
/// word, the scheme of rustc's `FxHasher`.
#[derive(Default, Clone, Copy)]
pub(crate) struct WordHasher(u64);

impl Hasher for WordHasher {
    fn finish(&self) -> u64 {
        // The multiply leaves the low bits of an aligned address at zero,
        // and the table indexes by the low bits.
        self.0.rotate_left(26)
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<WordHasher>>;

/// The [`WordHasher`] hash of `t`.
pub(crate) fn hash_of<T: Hash + ?Sized>(t: &T) -> u64 {
    let mut h = WordHasher::default();
    t.hash(&mut h);
    h.finish()
}
