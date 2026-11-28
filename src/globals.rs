use gxhash::{HashMap, HashMapExt};
use lazy_static::lazy_static;

use crate::general::set32::Set32;

pub const SET32_SIZE: usize = std::mem::size_of::<Set32>();
pub const U16_SIZE: usize = std::mem::size_of::<u16>();
pub const TEST_MODE: bool = false;
pub const FULL_ALPHABET: &str = "abcdefghijklmnopqrstuvwxyz'";
/// Small enough to check every solver layer by hand
pub const TINY_ALPHABET: &str = "abcdef";
/// Every letter, alphabetically. A letter's index is its distance from the end, so the first letter is the high bit
/// (`a` = 26 … `'` = 0 for the full alphabet).
#[cfg(not(feature = "tiny"))]
pub const ALPHABET: &str = FULL_ALPHABET;
#[cfg(feature = "tiny")]
pub const ALPHABET: &str = TINY_ALPHABET;
pub const NUM_LETTERS: usize = ALPHABET.len();
pub const LETTER_MAP_ALPHABET: [usize; NUM_LETTERS] = {
    let mut letter_map = [0; NUM_LETTERS];
    let mut i = 0;
    while i < NUM_LETTERS {
        letter_map[i] = i;
        i += 1;
    }
    letter_map
};

/// (index, char) of every letter in `ALPHABET`
fn alphabet_indices() -> impl Iterator<Item = (u8, char)> {
    ALPHABET
        .chars()
        .enumerate()
        .map(|(position, ch)| ((NUM_LETTERS - 1 - position) as u8, ch))
}

lazy_static! {
    pub static ref ASCII_CODE_TO_INDEX: HashMap<u8, u8> = {
        let mut m = HashMap::new();
        for (index, ch) in alphabet_indices() {
            m.insert(ch as u8, index);
        }
        m
    };

    pub static ref INDEX_TO_CHAR: HashMap<u8, String> = {
        let mut m = HashMap::new();
        for (index, ch) in alphabet_indices() {
            m.insert(index, ch.to_string());
        }
        m
    };

    pub static ref CHAR_TO_INDEX: HashMap<char, u8> = {
        let mut m = HashMap::new();
        for (index, ch) in alphabet_indices() {
            m.insert(ch, index);
        }
        m
    };
}
