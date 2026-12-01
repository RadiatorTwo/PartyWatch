//! Short room codes. The code is the only secret: the host derives its iroh key from it,
//! so a client can compute the host's endpoint id from the code alone.

use anyhow::{Result, anyhow};
use iroh::{EndpointAddr, SecretKey};
use iroh_tickets::endpoint::EndpointTicket;
use sha2::{Digest, Sha256};
use std::fmt;

/// Crockford base32: no I, L, O, U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const LEN: usize = 8;
const KEY_DOMAIN: &[u8] = b"partywatch/room-key/v1";

/// A normalized 8-character room code (40 random bits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomCode(String);

impl RoomCode {
    pub fn random() -> Self {
        let bytes = SecretKey::generate().to_bytes();
        let bits = bytes[..5]
            .iter()
            .fold(0u64, |acc, b| acc << 8 | u64::from(*b));
        let code = (0..LEN)
            .map(|i| ALPHABET[(bits >> (5 * (LEN - 1 - i)) & 31) as usize] as char)
            .collect();
        Self(code)
    }

    pub fn parse(input: &str) -> Result<Self> {
        let code: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            })
            .collect();
        if code.len() != LEN || !code.bytes().all(|b| ALPHABET.contains(&b)) {
            return Err(anyhow!("Ungültiger Code"));
        }
        Ok(Self(code))
    }

    /// The host's iroh secret key, derived from the code.
    pub fn secret_key(&self) -> SecretKey {
        let hash: [u8; 32] = Sha256::new()
            .chain_update(KEY_DOMAIN)
            .chain_update(self.0.as_bytes())
            .finalize()
            .into();
        SecretKey::from_bytes(&hash)
    }
}

impl fmt::Display for RoomCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", &self.0[..4], &self.0[4..])
    }
}

/// What a user typed into the join field: a room code or a full ticket.
#[derive(Debug, Clone)]
pub enum JoinTarget {
    Code(RoomCode),
    Ticket(EndpointAddr),
}

impl JoinTarget {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.starts_with("endpoint") {
            let ticket: EndpointTicket = input.parse().map_err(|_| anyhow!("Ungültiges Ticket"))?;
            Ok(Self::Ticket(ticket.endpoint_addr().clone()))
        } else {
            RoomCode::parse(input).map(Self::Code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_is_8_valid_chars_and_displays_grouped() {
        let c = RoomCode::random();
        let s = c.to_string();
        assert_eq!(s.len(), 9);
        assert_eq!(&s[4..5], "-");
        assert_eq!(RoomCode::parse(&s).unwrap(), c);
    }

    #[test]
    fn normalize_tolerates_typos() {
        assert_eq!(
            RoomCode::parse("k7qo-2xpl").unwrap(),
            RoomCode::parse("K7Q0 2XP1").unwrap()
        );
    }

    #[test]
    fn parse_rejects_bad_input() {
        for bad in ["", "ABC", "K7QM2XPAX", "K7QM-2XPU"] {
            assert!(RoomCode::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_rejects_empty() {
        assert!(JoinTarget::parse("   ").is_err());
    }

    #[test]
    fn key_is_deterministic_and_distinct() {
        let a = RoomCode::parse("K7QM-2XPA").unwrap();
        assert_eq!(a.secret_key().public(), a.secret_key().public());
        assert_ne!(
            a.secret_key().public(),
            RoomCode::parse("K7QM-2XPB").unwrap().secret_key().public()
        );
    }

    #[test]
    fn target_detects_ticket_vs_code() {
        let t = iroh_tickets::endpoint::EndpointTicket::new(iroh::EndpointAddr::new(
            iroh::SecretKey::from_bytes(&[7; 32]).public(),
        ))
        .to_string();
        assert!(matches!(
            JoinTarget::parse(&t).unwrap(),
            JoinTarget::Ticket(_)
        ));
        assert!(matches!(
            JoinTarget::parse("k7qm2xpa").unwrap(),
            JoinTarget::Code(_)
        ));
    }
}
