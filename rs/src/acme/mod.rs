//! ACME certificate issuance (phase 2).

pub mod dns;

use std::collections::HashMap;
use std::sync::RwLock;

/// HTTP-01 challenges being answered: token -> key authorization.
#[derive(Default)]
pub struct Challenges(RwLock<HashMap<String, String>>);

impl Challenges {
    pub fn insert(&self, token: &str, key_auth: &str) {
        self.0.write().expect("challenges lock").insert(token.into(), key_auth.into());
    }

    pub fn remove(&self, token: &str) {
        self.0.write().expect("challenges lock").remove(token);
    }

    pub fn get(&self, token: &str) -> Option<String> {
        self.0.read().expect("challenges lock").get(token).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges() {
        let c = Challenges::default();
        c.insert("t", "k");
        assert_eq!(c.get("t").as_deref(), Some("k"));
        c.remove("t");
        assert_eq!(c.get("t"), None);
    }
}
