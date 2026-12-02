//! Petits utilitaires partagés.

use std::sync::OnceLock;

/// Encode une chaîne en pourcents (caractères non réservés conservés), pour
/// un paramètre de query ou un `filename*` RFC 5987.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Auto-inscription activée ? `REGISTRATION=0` la désactive (routes
/// /register absentes, liens « Sign up » masqués) ; ouverte par défaut.
/// Lu une fois au démarrage ; appelé aussi depuis les templates.
pub fn registration_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("REGISTRATION").unwrap_or_default() != "0")
}

/// Empreinte FNV-1a 64 bits, stable d'une version de Rust à l'autre (au
/// contraire de `DefaultHasher`) : pour ce qui est enregistré en base, comme
/// les ancres des commentaires de revue. Les octets sont fournis
/// explicitement (pas de trait `Hash`, dont l'encodage n'est pas garanti).
pub struct Fnv64(u64);

impl Fnv64 {
    pub fn new() -> Self {
        Fnv64(0xcbf2_9ce4_8422_2325)
    }

    pub fn write(&mut self, bytes: &[u8]) -> &mut Self {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        self
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

/// Empreinte FNV-1a 64 bits d'une suite d'octets.
pub fn fnv64(bytes: &[u8]) -> u64 {
    Fnv64::new().write(bytes).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv64_matches_reference_vectors() {
        assert_eq!(fnv64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv64(b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(Fnv64::new().write(b"foo").write(b"bar").finish(), fnv64(b"foobar"));
    }

    #[test]
    fn urlencode_keeps_unreserved_and_encodes_the_rest() {
        assert_eq!(urlencode("a-Z_0.~"), "a-Z_0.~");
        assert_eq!(urlencode("a b/é?"), "a%20b%2F%C3%A9%3F");
        assert_eq!(urlencode(""), "");
    }
}
