//! Key space. Every key has 16 bytes. An absent key sorts right after an
//! existing one, so a table cannot rule it out by its key range and the bloom
//! filter has to do the work.

#![allow(dead_code)] // Used once the generator exists (stage 2).

pub fn existing(index: u64) -> String {
    format!("key:{index:011}0")
}

pub fn absent(index: u64) -> String {
    format!("key:{index:011}1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_16_bytes_and_interleave() {
        assert_eq!(existing(9_999_999).len(), 16);
        assert!(existing(7) < absent(7) && absent(7) < existing(8));
    }
}
