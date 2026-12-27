//! Pairing: proves that both machines were given the same 6-digit code
//! without ever sending it.
//!
//! The code is random and shown on one machine; the user types it on the
//! other. Both feed it into SPAKE2, a password-authenticated key exchange,
//! together with the certificate fingerprints each side sees. The resulting
//! keys only match if the codes match *and* nobody sits in between. Someone
//! without the code gets a single guess per exchange and learns nothing they
//! could use to work the code out offline.

use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};

pub type Proof = [u8; 32];

/// The exchange between sending our half and receiving the other one.
pub struct Exchange(Spake2<Ed25519Group>);

/// The shared key (only the same on both sides if the codes are).
pub struct Key(Vec<u8>);

/// A new random code to show to the user.
pub fn new_code() -> String {
    format!("{:06}", rand::random_range(0..1_000_000u32))
}

/// Start as the machine where the code is typed. Returns the message to send.
pub fn start_initiator(code: &str, my_fp: &str, peer_fp: &str) -> (Exchange, Vec<u8>) {
    let (s, msg) = Spake2::<Ed25519Group>::start_a(
        &Password::new(code.as_bytes()),
        &Identity::new(my_fp.as_bytes()),
        &Identity::new(peer_fp.as_bytes()),
    );
    (Exchange(s), msg)
}

/// Start as the machine that shows the code. Returns the message to send.
pub fn start_responder(code: &str, my_fp: &str, peer_fp: &str) -> (Exchange, Vec<u8>) {
    let (s, msg) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code.as_bytes()),
        &Identity::new(peer_fp.as_bytes()),
        &Identity::new(my_fp.as_bytes()),
    );
    (Exchange(s), msg)
}

impl Exchange {
    pub fn finish(self, their_msg: &[u8]) -> Option<Key> {
        self.0.finish(their_msg).ok().map(Key)
    }
}

impl Key {
    fn proof(&self, role: &str) -> Proof {
        let mut h = Sha256::new();
        h.update(b"smk-pair-v2|");
        h.update(role);
        h.update(b"|");
        h.update(&self.0);
        h.finalize().into()
    }
    pub fn initiator_proof(&self) -> Proof {
        self.proof("initiator")
    }
    pub fn responder_proof(&self) -> Proof {
        self.proof("responder")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(code_a: &str, code_b: &str, b_seen_by_a: &str, a_seen_by_b: &str) -> (Key, Key) {
        let (a, ma) = start_initiator(code_a, "fp-a", b_seen_by_a);
        let (b, mb) = start_responder(code_b, "fp-b", a_seen_by_b);
        (a.finish(&mb).unwrap(), b.finish(&ma).unwrap())
    }

    #[test]
    fn proofs_match_only_with_same_code_and_no_one_in_between() {
        let (a, b) = keys("123456", "123456", "fp-b", "fp-a");
        assert_eq!(a.initiator_proof(), b.initiator_proof());
        assert_eq!(a.responder_proof(), b.responder_proof());
        assert_ne!(a.initiator_proof(), a.responder_proof());

        let (a, b) = keys("123456", "123457", "fp-b", "fp-a");
        assert_ne!(a.initiator_proof(), b.initiator_proof());

        // Someone relaying the messages has their own certificate.
        let (a, b) = keys("123456", "123456", "fp-evil", "fp-evil");
        assert_ne!(a.initiator_proof(), b.initiator_proof());
    }

    #[test]
    fn garbage_is_refused() {
        let (b, _) = start_responder("123456", "fp-b", "fp-a");
        assert!(b.finish(b"nonsense").is_none());
    }

    #[test]
    fn codes_are_six_digits() {
        assert!((0..100).map(|_| new_code()).all(|c| c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit())));
    }
}
