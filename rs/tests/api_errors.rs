//! `web/src/lib/api-errors.gen.ts` lists every API error code with its English message.
//! Regenerate it with `UPDATE_API_ERRORS=1 cargo test --test api_errors`.

use std::collections::BTreeMap;
use std::path::Path;

use regex::Regex;

const HEADER: &str = r#"// Generated from rs/src by rs/tests/api_errors.rs: do not edit by hand.
// UPDATE_API_ERRORS=1 cargo test --test api_errors
import type { MessageDescriptor } from '@lingui/core';
import { msg } from '@lingui/core/macro';

export const apiErrors: Record<string, MessageDescriptor> = {
"#;

/// Collects `code -> message` from every `ApiError::new(..)` and `bad(..)` call in a source file.
/// A call it can't read fails the test, so no code goes unnoticed.
fn collect(file: &str, source: &str, codes: &mut BTreeMap<String, String>) {
    // Unit tests make up their own codes.
    let source = source.split("#[cfg(test)]\nmod tests").next().unwrap();
    let call = Regex::new(r"(fn\s+|\|)?\b(?:ApiError::new|bad)\(").unwrap();
    let literal = Regex::new(r#"^\s*(?:StatusCode::\w+,\s*)?"(\w+)",\s*"((?s:[^"\\]|\\.)*)",?\s*\)"#).unwrap();
    // The body of a `bad(code, message)` helper.
    let forwarded = Regex::new(r"^\s*StatusCode::\w+,\s*code,\s*message\)").unwrap();
    // A `\` at the end of a line continues a Rust string.
    let continuation = Regex::new(r"\\\n\s*").unwrap();
    for m in call.captures_iter(source) {
        if m.get(1).is_some() {
            continue; // the definition of a helper
        }
        let rest = &source[m.get(0).unwrap().end()..];
        if forwarded.is_match(rest) {
            continue;
        }
        let Some(c) = literal.captures(rest) else {
            panic!("{file}: write the code and message of this error as string literals: {}", &rest[..rest.len().min(120)]);
        };
        let message = continuation.replace_all(&c[2], "").replace("\\\"", "\"").replace("\\\\", "\\");
        let previous = codes.insert(c[1].to_string(), message.clone());
        assert!(previous.as_ref().is_none_or(|p| *p == message), "{file}: {} has two messages: {previous:?} and {message:?}", &c[1]);
    }
}

fn walk(dir: &Path, api: &Path, codes: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, api, codes);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            // Outside `api/`, only files that use `ApiError`: elsewhere `bad` is something else.
            if path.starts_with(api) || source.contains("ApiError") {
                collect(&path.display().to_string(), &source, codes);
            }
        }
    }
}

#[test]
fn panel_lists_every_api_error() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut codes = BTreeMap::new();
    walk(&root.join("src"), &root.join("src/api"), &mut codes);
    assert!(codes.len() > 100, "only {} codes found", codes.len());

    let quote = |s: &str| serde_json::to_string(s).unwrap();
    let lines: String = codes
        .iter()
        .map(|(code, message)| {
            format!("  {code}: msg({{ context: \"api:{code}\", message: {} }}),\n", quote(message))
        })
        .collect();
    let want = format!("{HEADER}{lines}}};\n");

    let file = root.join("../web/src/lib/api-errors.gen.ts");
    if std::env::var_os("UPDATE_API_ERRORS").is_some() {
        std::fs::write(&file, &want).unwrap();
    }
    let got = std::fs::read_to_string(&file).unwrap();
    let diff: Vec<String> = want
        .lines()
        .filter(|l| !got.lines().any(|g| g == *l))
        .map(|l| format!("+{l}"))
        .chain(got.lines().filter(|l| !want.lines().any(|w| w == *l)).map(|l| format!("-{l}")))
        .collect();
    assert!(got == want, "api-errors.gen.ts is out of date: run UPDATE_API_ERRORS=1 cargo test --test api_errors\n{}", diff.join("\n"));
}
