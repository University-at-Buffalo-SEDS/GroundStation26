//! One-time station pairing codes.
//!
//! Eight Crockford base32 symbols (40 bits from the system CSPRNG), shown as
//! `XXXX-XXXX`. Entry is case-insensitive; spaces and hyphens are ignored and
//! the Crockford look-alikes `I`/`L` read as `1` and `O` as `0`. The code is a
//! secret for its short life: it is never logged, `Debug` redacts it and the
//! bytes are cleared when it is dropped.
use ring::rand::SecureRandom;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Symbols in a code.
pub(crate) const LEN: usize = 8;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Code([u8; LEN]);

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Code(<redacted>)")
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // Volatile so the clear is not optimised away as a dead store.
            // SAFETY: `byte` is a valid, aligned, exclusive reference.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

impl Code {
    /// A fresh code from the system CSPRNG.
    pub(crate) fn generate(rng: &dyn SecureRandom) -> Result<Self, String> {
        let mut raw = [0u8; 5];
        rng.fill(&mut raw)
            .map_err(|_| "system randomness unavailable".to_string())?;
        let bits = raw.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
        let mut out = [0u8; LEN];
        for (i, symbol) in out.iter_mut().enumerate() {
            *symbol = ALPHABET[((bits >> (35 - 5 * i)) & 31) as usize];
        }
        Ok(Self(out))
    }

    /// Read a code as an operator typed it.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let bad = || {
            "Enter the 8-character code shown on the primary GroundStation (for example 7K3M-9QXA)."
                .to_string()
        };
        let mut out = [0u8; LEN];
        let mut len = 0;
        for c in text.chars() {
            if c.is_whitespace() || c == '-' {
                continue;
            }
            let symbol = match c.to_ascii_uppercase() {
                'I' | 'L' => b'1',
                'O' => b'0',
                c if c.is_ascii() && ALPHABET.contains(&(c as u8)) => c as u8,
                _ => return Err(bad()),
            };
            if len == LEN {
                return Err(bad());
            }
            out[len] = symbol;
            len += 1;
        }
        if len != LEN {
            return Err(bad());
        }
        Ok(Self(out))
    }

    /// `XXXX-XXXX`, for the admin who shows it.
    pub(crate) fn display(&self) -> String {
        let text = std::str::from_utf8(&self.0).expect("ASCII alphabet");
        format!("{}-{}", &text[..4], &text[4..])
    }

    /// The canonical symbols, the only form fed to the key derivation.
    pub(super) fn canonical(&self) -> &[u8; LEN] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_eight_crockford_symbols_shown_in_two_groups() {
        let rng = ring::rand::SystemRandom::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let code = Code::generate(&rng).unwrap();
            let shown = code.display();
            assert_eq!(shown.len(), 9);
            assert_eq!(&shown[4..5], "-");
            assert!(
                shown
                    .bytes()
                    .filter(|b| *b != b'-')
                    .all(|b| ALPHABET.contains(&b))
            );
            assert_eq!(Code::parse(&shown).unwrap(), code);
            seen.insert(shown);
        }
        assert!(
            seen.len() > 195,
            "40 random bits do not repeat in 200 draws"
        );
    }

    #[test]
    fn entry_is_case_insensitive_and_forgiving_of_look_alikes_and_spacing() {
        let canonical = Code::parse("7K3M-9QXA").unwrap();
        for typed in ["7k3m9qxa", " 7K3M 9QXA ", "7k3m-9qxa", "7K3M--9QXA"] {
            assert_eq!(Code::parse(typed).unwrap(), canonical, "{typed}");
        }
        assert_eq!(
            Code::parse("IL0O-ilOo").unwrap(),
            Code::parse("1100-1100").unwrap()
        );
        for bad in [
            "",
            "7K3M-9QX",
            "7K3M-9QXAB",
            "7K3M-9QXU",
            "7K3M-9QX!",
            "7K3M-9QXÄ",
            "７K3M-9QXA",
        ] {
            assert!(Code::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn debug_never_shows_the_code() {
        let code = Code::parse("7K3M-9QXA").unwrap();
        let text = format!("{code:?}");
        assert!(!text.contains("7K3M") && !text.contains("9QXA"), "{text}");
    }
}
