//! `_redirects` and `_headers` files. Task 5 fills in the bodies.
// Task 5 removes this: the placeholder bodies do not read every field yet.
#![allow(dead_code)]

use axum::http::HeaderMap;

#[derive(Clone, Debug)]
pub struct RedirectRule {}

#[derive(Clone, Debug)]
pub struct HeaderRule {}

#[derive(Debug, Default)]
pub struct Rules {
    pub redirects: Vec<RedirectRule>,
    pub headers: Vec<HeaderRule>,
}

pub fn parse_redirects(_data: &[u8]) -> Vec<RedirectRule> {
    Vec::new()
}

pub fn parse_headers(_data: &[u8]) -> Vec<HeaderRule> {
    Vec::new()
}

impl Rules {
    /// The destination and status of the first redirect that matches `path`.
    pub fn find(&self, _path: &str) -> Option<(String, u16)> {
        None
    }

    pub fn apply_headers(&self, _headers: &mut HeaderMap, _path: &str) {}
}
