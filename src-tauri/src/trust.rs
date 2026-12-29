//! Who is trusted, and the short code two people compare when they first meet.

use std::{fs, io, path::Path};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::identity::hex;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Friend {
    pub id: String,
    pub name: String,
    pub computer: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Store {
    pub friends: Vec<Friend>,
    pub blocked: Vec<Friend>,
    pub name: String,
    pub visible: bool,
}

impl Default for Store {
    fn default() -> Store {
        Store { friends: Vec::new(), blocked: Vec::new(), name: String::new(), visible: true }
    }
}

/// What this device is to us, decided from its key.
#[derive(Debug, PartialEq, Eq)]
pub enum Trust {
    Blocked,
    Friend,
    /// Looks like a friend by name, but holds a different key.
    KeyChanged,
    Stranger,
}

impl Store {
    pub fn load(dir: &Path) -> Store {
        fs::read(dir.join("friends.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let tmp = dir.join("friends.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, dir.join("friends.json"))
    }

    pub fn assess(&self, id: &str, name: &str, computer: &str) -> Trust {
        if self.blocked.iter().any(|f| f.id == id) {
            Trust::Blocked
        } else if self.friends.iter().any(|f| f.id == id) {
            Trust::Friend
        } else if self.friends.iter().any(|f| f.name == name && f.computer == computer) {
            Trust::KeyChanged
        } else {
            Trust::Stranger
        }
    }

    /// Only called after both people agreed on the code. A new key replaces the old one.
    pub fn remember(&mut self, friend: Friend) {
        self.friends.retain(|f| f.id != friend.id && !(f.name == friend.name && f.computer == friend.computer));
        self.friends.push(friend);
    }
}

pub type Nonce = [u8; 32];

pub fn random<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    SystemRandom::new().fill(&mut out).expect("the system random generator failed");
    out
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        // Length first, so two different lists of parts never hash the same.
        ctx.update(&(part.len() as u64).to_le_bytes());
        ctx.update(part);
    }
    ctx.finish().as_ref().try_into().expect("SHA-256 is 32 bytes")
}

/// Sent before the nonce itself, so the asker cannot pick it after seeing ours.
pub fn commitment(nonce: &Nonce) -> String {
    hex(&sha256(&[b"beside-commit-v1", nonce]))
}

/// Six digits from both pinned keys and both fresh random values.
pub fn short_code(asker_id: &str, asked_id: &str, asker_nonce: &Nonce, asked_nonce: &Nonce) -> String {
    let digest = sha256(&[b"beside-code-v1", asker_id.as_bytes(), asked_id.as_bytes(), asker_nonce, asked_nonce]);
    let number = u64::from_le_bytes(digest[..8].try_into().expect("8 bytes")) % 1_000_000;
    format!("{:03} {:03}", number / 1000, number % 1000)
}

pub fn nonce_from_hex(text: &str) -> Option<Nonce> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_get_the_same_code_and_a_middle_man_does_not() {
        let (a, b) = (random::<32>(), random::<32>());
        let commit = commitment(&a);
        // What the asked side does: check the reveal against the commitment.
        let revealed = nonce_from_hex(&hex(&a)).unwrap();
        assert_eq!(commitment(&revealed), commit);
        assert_ne!(commitment(&b), commit, "a swapped nonce is noticed");

        let code = short_code("alex", "sam", &a, &b);
        assert_eq!(code, short_code("alex", "sam", &revealed, &b));
        assert_eq!(code.len(), 7);
        // Any change of key or nonce changes the code.
        assert_ne!(code, short_code("mallory", "sam", &a, &b));
        assert_ne!(code, short_code("alex", "mallory", &a, &b));
        assert_ne!(code, short_code("alex", "sam", &b, &a));
    }

    #[test]
    fn only_a_pinned_key_is_a_friend() {
        let mut store = Store::default();
        assert_eq!(store.assess("key1", "Alex", "ALEX-PC"), Trust::Stranger);
        store.remember(Friend { id: "key1".into(), name: "Alex".into(), computer: "ALEX-PC".into() });
        assert_eq!(store.assess("key1", "Alex", "ALEX-PC"), Trust::Friend);
        assert_eq!(store.assess("key2", "Alex", "ALEX-PC"), Trust::KeyChanged);
        store.blocked.push(Friend { id: "key1".into(), name: "Alex".into(), computer: "ALEX-PC".into() });
        assert_eq!(store.assess("key1", "Alex", "ALEX-PC"), Trust::Blocked);
    }
}
