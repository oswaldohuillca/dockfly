//! `_redirects` and `_headers` files, as in Cloudflare Pages and Netlify (Go's `rules.go`).

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use regex::Regex;

pub const REDIRECTS_FILE: &str = "_redirects";
pub const HEADERS_FILE: &str = "_headers";
const MAX_RULES: usize = 2000;
/// Go's `bufio.Scanner` stops at a line this long.
const MAX_LINE: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct RedirectRule {
    from: Regex,
    names: Vec<String>,
    pub to: String,
    /// 200 = rewrite (serves another file without changing the URL).
    pub status: u16,
}

#[derive(Clone, Debug)]
pub struct HeaderRule {
    from: Regex,
    pub set: Vec<(HeaderName, HeaderValue)>,
    pub remove: Vec<HeaderName>,
}

#[derive(Debug, Default)]
pub struct Rules {
    pub redirects: Vec<RedirectRule>,
    pub headers: Vec<HeaderRule>,
}

fn is_name_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

/// Turns "/blog/:slug/*" into an anchored regular expression that captures the parameters
/// (`:slug`) and the wildcard (`:splat`).
fn pattern(p: &str) -> Option<(Regex, Vec<String>)> {
    let mut re = String::from("^");
    let mut names = Vec::new();
    let mut it = p.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '*' => {
                re.push_str("(.*)");
                names.push("splat".to_string());
            }
            ':' if it.peek().is_some_and(|n| is_name_char(*n)) => {
                let mut name = String::new();
                while let Some(&n) = it.peek().filter(|n| is_name_char(**n)) {
                    name.push(n);
                    it.next();
                }
                re.push_str("([^/]+)");
                names.push(name);
            }
            c => re.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    re.push('$');
    Regex::new(&re).ok().map(|r| (r, names))
}

fn scan_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().take_while(|l| l.len() < MAX_LINE)
}

/// Reads a `_redirects` file: "from to [code]" per line.
pub fn parse_redirects(data: &[u8]) -> Vec<RedirectRule> {
    let text = String::from_utf8_lossy(data);
    let mut out = Vec::new();
    for line in scan_lines(&text) {
        if out.len() >= MAX_RULES {
            break;
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 2 || !f[0].starts_with('/') {
            continue;
        }
        let mut status = 302; // as in Cloudflare Pages: 302 by default
        if f.len() >= 3 {
            match f[2].strip_suffix('!').unwrap_or(f[2]).parse::<i32>() {
                Ok(n) => status = n,
                Err(_) => continue,
            }
        }
        if !matches!(status, 200 | 301 | 302 | 303 | 307 | 308) {
            continue;
        }
        // Some browsers treat protocol-relative targets ("//host") or ones with "\" as external:
        // an open redirect. They are rejected.
        if f[1].contains('\\') || f[1].starts_with("//") {
            continue;
        }
        // A rewrite can only point at another path of the site itself.
        if status == 200 && !f[1].starts_with('/') {
            continue;
        }
        let Some((from, names)) = pattern(f[0]) else { continue };
        out.push(RedirectRule { from, names, to: f[1].to_string(), status: status as u16 });
    }
    out
}

/// Reads a `_headers` file: a path and, indented below it, its headers ("Name: value", or
/// "! Name" to remove one).
pub fn parse_headers(data: &[u8]) -> Vec<HeaderRule> {
    let text = String::from_utf8_lossy(data);
    let mut out: Vec<HeaderRule> = Vec::new();
    // Whether the lines below belong to the last rule in `out`.
    let mut in_rule = false;
    for raw in scan_lines(&text) {
        // Go lets one rule past the limit in, and then stops.
        if out.len() > MAX_RULES {
            break;
        }
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !raw.starts_with([' ', '\t']) {
            in_rule = false;
            if line.starts_with('/') {
                // A pattern that does not compile still takes the rule's place, matching nothing.
                let from = pattern(line).map_or_else(|| Regex::new("^$a").unwrap(), |p| p.0);
                out.push(HeaderRule { from, set: Vec::new(), remove: Vec::new() });
                in_rule = true;
            }
            continue;
        }
        let Some(cur) = out.last_mut().filter(|_| in_rule) else { continue };
        if let Some(name) = line.strip_prefix('!') {
            if let Ok(n) = HeaderName::from_bytes(name.trim().as_bytes()) {
                cur.remove.push(n);
            }
        } else if let Some((name, value)) = line.split_once(':') {
            // Set-Cookie would allow planting cookies on the parent domain (cookie tossing
            // against the panel if they share a domain).
            let (Ok(key), Ok(value)) = (HeaderName::from_bytes(name.trim().as_bytes()), HeaderValue::from_bytes(value.trim().as_bytes())) else {
                continue;
            };
            if key != axum::http::header::SET_COOKIE {
                match cur.set.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = value,
                    None => cur.set.push((key, value)),
                }
            }
        }
    }
    out
}

impl Rules {
    /// The destination and status of the first redirect that matches `path`, with the
    /// parameters substituted.
    pub fn find(&self, path: &str) -> Option<(String, u16)> {
        self.redirects.iter().find_map(|rule| {
            let m = rule.from.captures(path)?;
            let mut to = rule.to.clone();
            for (i, name) in rule.names.iter().enumerate() {
                to = to.replace(&format!(":{name}"), m.get(i + 1).map_or("", |g| g.as_str()));
            }
            if rule.to.starts_with('/') {
                // A splat can start with "\" or a tab or newline: browsers drop the control
                // characters and read "\" as "/", so "/\evil.com" would leave the site. Go has the
                // same hole; a path target here stays a path on this site.
                to = format!("/{}", to.trim_start_matches(['/', '\\', '\t', '\n', '\r']));
            }
            Some((to, rule.status))
        })
    }

    /// Adds (or removes) the headers of the rules that match `path`.
    pub fn apply_headers(&self, headers: &mut HeaderMap, path: &str) {
        for rule in self.headers.iter().filter(|r| r.from.is_match(path)) {
            for (k, v) in &rule.set {
                headers.insert(k.clone(), v.clone());
            }
            for k in &rule.remove {
                headers.remove(k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_follow_go() {
        let rules = Rules {
            redirects: parse_redirects(b"# c\n/a /b 301!\n/blog/* /p/:splat\n/u/:id/:id /x/:id\n/evil //h 301\n/bad /b 404\n/rw /nope 200\nnoslash /b\n/x /y 301 extra\n"),
            headers: vec![],
        };
        assert_eq!(rules.redirects.len(), 5);
        assert_eq!(rules.find("/a"), Some(("/b".into(), 301)));
        assert_eq!(rules.find("/blog/a/b"), Some(("/p/a/b".into(), 302)));
        assert_eq!(rules.find("/u/1/2"), Some(("/x/1".into(), 302)));
        assert_eq!(rules.find("/u/1"), None);
        assert_eq!(rules.find("/evil"), None);
    }

    #[test]
    fn headers_follow_go() {
        let rules = parse_headers(b"/*\n  X-A: 1\n  X-A: 2\n  Set-Cookie: a=b\n/x\n  ! X-A\n  bad line\nnotapath\n  X-B: 1\n");
        assert_eq!(rules.len(), 2);
        let r = Rules { redirects: vec![], headers: rules };
        let mut h = HeaderMap::new();
        r.apply_headers(&mut h, "/y");
        assert_eq!(h["x-a"], "2");
        assert!(h.get("set-cookie").is_none() && h.get("x-b").is_none());
        r.apply_headers(&mut h, "/x");
        assert!(h.get("x-a").is_none());
    }

    #[test]
    fn rule_limits() {
        let many: String = (0..2100).map(|i| format!("/p{i} /q 301\n")).collect();
        assert_eq!(parse_redirects(many.as_bytes()).len(), 2000);
        // Headers: the 2,001st rule is read, and nothing after it.
        let many: String = (0..2100).map(|i| format!("/p{i}\n  X-A: 1\n")).collect();
        assert_eq!(parse_headers(many.as_bytes()).len(), 2001);
        assert!(parse_headers(many.as_bytes())[2000].set.is_empty());
    }
}
