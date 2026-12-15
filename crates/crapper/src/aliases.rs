//! Path-alias extraction from `tsconfig*.json`, `jsconfig.json`, and `vite/vitest.config.*`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::path_util::{relative_posix, resolve_path};

pub(crate) const VITE_CONFIG_FILES: &[&str] = &[
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.cts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vitest.config.cjs",
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.cts",
    "vite.config.js",
    "vite.config.mjs",
    "vite.config.cjs",
];

/// One normalized alias mapping relative to the repository root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AliasRule {
    /// Exact specifier match (e.g. `@domain` -> `src/domain/index.ts`).
    Exact { find: String, replacement: String },
    /// Prefix match with trailing slash (e.g. `@renderer/` -> `src/renderer/src/`).
    Prefix { prefix: String, replacement: String },
}

impl AliasRule {
    fn sort_key(&self) -> (u8, usize, &str) {
        match self {
            Self::Exact { find, .. } => (0, usize::MAX - find.len(), find.as_str()),
            Self::Prefix { prefix, .. } => (1, usize::MAX - prefix.len(), prefix.as_str()),
        }
    }

    /// Apply this rule to an import specifier, returning a root-relative POSIX path if matched.
    pub fn resolve(&self, specifier: &str) -> Option<String> {
        match self {
            Self::Exact { find, replacement } => {
                (specifier == find).then(|| replacement.clone())
            }
            Self::Prefix {
                prefix,
                replacement,
            } => {
                let tail = specifier.strip_prefix(prefix)?;
                let base = replacement.trim_end_matches('/');
                if base.is_empty() {
                    Some(tail.to_string())
                } else if tail.is_empty() {
                    Some(base.to_string())
                } else {
                    Some(format!("{base}/{tail}"))
                }
            }
        }
    }
}

/// Ordered collection of path alias rules and `baseUrl` roots discovered for a repository.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AliasTable {
    rules: Vec<AliasRule>,
    base_urls: Vec<String>,
}

impl AliasTable {
    /// Discover and parse aliases from `tsconfig*.json`, `jsconfig.json`, and `vite/vitest.config.*`.
    pub fn load(root: &Path) -> Self {
        let root_resolved = resolve_path(root);
        let mut rules = Vec::new();
        let mut base_urls = Vec::new();
        let mut visited = HashSet::new();

        for cfg in discover_ts_js_configs(&root_resolved) {
            load_tsconfig_recursive(&cfg, &root_resolved, &mut visited, &mut rules, &mut base_urls);
        }

        for &name in VITE_CONFIG_FILES {
            let cfg = root_resolved.join(name);
            if cfg.is_file()
                && let Ok(text) = std::fs::read_to_string(&cfg)
            {
                parse_vite_config_aliases(&text, &root_resolved, &mut rules);
            }
        }

        let mut table = Self::from_rules(rules);
        dedup_keep_order(&mut base_urls);
        table.base_urls = base_urls;
        table
    }

    /// Build a deduplicated, specificity-sorted table from raw rules.
    pub fn from_rules(mut rules: Vec<AliasRule>) -> Self {
        rules.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        let mut seen = HashSet::new();
        rules.retain(|r| seen.insert(r.clone()));
        Self {
            rules,
            base_urls: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn rules(&self) -> &[AliasRule] {
        &self.rules
    }

    /// Discovered `compilerOptions.baseUrl` entries normalized relative to repository root (`""` = root).
    pub fn base_urls(&self) -> &[String] {
        &self.base_urls
    }

    /// Return all root-relative POSIX candidates produced by matching alias rules for `specifier`.
    pub fn resolve_all(&self, specifier: &str) -> Vec<String> {
        let mut out = Vec::new();
        for rule in &self.rules {
            if let Some(mapped) = rule.resolve(specifier)
                && !out.contains(&mapped)
            {
                out.push(mapped);
            }
        }
        out
    }

    /// Quick check whether `specifier` starts with or equals any configured alias.
    pub fn matches_any(&self, specifier: &str) -> bool {
        self.rules.iter().any(|rule| match rule {
            AliasRule::Exact { find, .. } => specifier == find,
            AliasRule::Prefix { prefix, .. } => specifier.starts_with(prefix),
        })
    }
}

fn discover_ts_js_configs(root_resolved: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root_resolved) else {
        return Vec::new();
    };
    let mut configs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                    name == "tsconfig.json"
                        || name == "jsconfig.json"
                        || (name.starts_with("tsconfig.") && name.ends_with(".json"))
                })
        })
        .collect();
    configs.sort();
    configs
}

fn dedup_keep_order(items: &mut Vec<String>) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

fn copy_json_string(bytes: &[u8], start: usize, out: &mut Vec<u8>) -> usize {
    out.push(b'"');
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        out.push(b);
        i += 1;
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            break;
        }
    }
    i
}

fn skip_jsonc_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let next = *bytes.get(i + 1)?;
    if next == b'/' {
        let mut cur = i + 2;
        while cur < bytes.len() && bytes[cur] != b'\n' {
            cur += 1;
        }
        return Some(cur);
    }
    if next == b'*' {
        let mut cur = i + 2;
        while cur + 1 < bytes.len() && !(bytes[cur] == b'*' && bytes[cur + 1] == b'/') {
            cur += 1;
        }
        return Some((cur + 2).min(bytes.len()));
    }
    None
}

fn strip_jsonc_comments(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            i = copy_json_string(bytes, i, &mut out);
        } else if b == b'/'
            && let Some(next_i) = skip_jsonc_comment(bytes, i)
        {
            i = next_i;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

fn is_trailing_comma(bytes: &[u8], comma_idx: usize) -> bool {
    let mut k = comma_idx + 1;
    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
        k += 1;
    }
    bytes.get(k).is_some_and(|b| matches!(b, b'}' | b']'))
}

fn strip_trailing_commas(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            i = copy_json_string(bytes, i, &mut out);
        } else if b == b',' && is_trailing_comma(bytes, i) {
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

/// Strip `//` and `/* ... */` comments and trailing commas from JSONC while preserving strings.
pub fn strip_jsonc(input: &str) -> String {
    let no_comments = strip_jsonc_comments(input.as_bytes());
    let cleaned = strip_trailing_commas(&no_comments);
    String::from_utf8(cleaned).unwrap_or_else(|_| input.to_string())
}

fn normalize_rel_under_root(
    base_dir: &Path,
    raw_target: &str,
    root_resolved: &Path,
) -> Option<String> {
    let clean = raw_target.replace('\\', "/");
    let joined = base_dir.join(&clean);
    let normalized = normalize_lexical(&joined);
    relative_posix(&normalized, root_resolved).or_else(|| {
        let trimmed = clean.trim_start_matches("./").trim_start_matches('/');
        (!trimmed.is_empty() && !trimmed.starts_with("..")).then(|| trimmed.to_string())
    })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(stack.last(), Some(Component::RootDir | Component::Prefix(_))) {
                    stack.pop();
                }
            }
            other => stack.push(other),
        }
    }
    stack.iter().collect()
}

fn follow_tsconfig_links(
    val: &Value,
    cfg_dir: &Path,
    root_resolved: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<AliasRule>,
    base_urls: &mut Vec<String>,
) {
    if let Some(ext) = val.get("extends").and_then(Value::as_str)
        && ext.starts_with('.')
    {
        let next = cfg_dir.join(ext);
        let next = if next.extension().is_none() {
            next.with_extension("json")
        } else {
            next
        };
        load_tsconfig_recursive(&next, root_resolved, visited, out, base_urls);
    }
    let Some(refs) = val.get("references").and_then(Value::as_array) else {
        return;
    };
    for p in refs
        .iter()
        .filter_map(|item| item.get("path").and_then(Value::as_str))
    {
        let target = cfg_dir.join(p);
        let target = if target.is_dir() {
            target.join("tsconfig.json")
        } else {
            target
        };
        load_tsconfig_recursive(&target, root_resolved, visited, out, base_urls);
    }
}

fn push_tsconfig_path_rule(
    pattern: &str,
    target: &str,
    base_dir: &Path,
    root_resolved: &Path,
    out: &mut Vec<AliasRule>,
) {
    if let Some(prefix) = pattern.strip_suffix('*') {
        let target_prefix = target.strip_suffix('*').unwrap_or(target);
        if let Some(repl) = normalize_rel_under_root(base_dir, target_prefix, root_resolved) {
            out.push(AliasRule::Prefix {
                prefix: format!("{}/", prefix.trim_end_matches('/')),
                replacement: format!("{}/", repl.trim_end_matches('/')),
            });
        }
    } else if let Some(repl) = normalize_rel_under_root(base_dir, target, root_resolved) {
        out.push(AliasRule::Exact {
            find: pattern.to_string(),
            replacement: repl,
        });
    }
}

fn load_tsconfig_recursive(
    cfg_path: &Path,
    root_resolved: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<AliasRule>,
    base_urls: &mut Vec<String>,
) {
    let resolved = resolve_path(cfg_path);
    if !resolved.is_file() || !visited.insert(resolved.clone()) {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&resolved) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&strip_jsonc(&raw)) else {
        return;
    };
    let cfg_dir = resolved.parent().unwrap_or(root_resolved);
    follow_tsconfig_links(&val, cfg_dir, root_resolved, visited, out, base_urls);

    let Some(co) = val.get("compilerOptions").and_then(Value::as_object) else {
        return;
    };
    let base_dir = if let Some(raw_base) = co.get("baseUrl").and_then(Value::as_str) {
        let dir = normalize_lexical(&cfg_dir.join(raw_base));
        if let Some(rel) = relative_posix(&dir, root_resolved)
            .or_else(|| normalize_rel_under_root(cfg_dir, raw_base, root_resolved))
        {
            base_urls.push(rel.trim_matches('/').to_string());
        }
        dir
    } else {
        cfg_dir.to_path_buf()
    };
    let Some(paths) = co.get("paths").and_then(Value::as_object) else {
        return;
    };
    for (pattern, targets_val) in paths {
        let Some(targets) = targets_val.as_array() else {
            continue;
        };
        for target in targets.iter().filter_map(Value::as_str) {
            push_tsconfig_path_rule(pattern, target, &base_dir, root_resolved, out);
        }
    }
}

static VITE_FIND_STRING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"find\s*:\s*['"]([^'"]+)['"]\s*,\s*replacement\s*:\s*(?:(?:path\.)?resolve\s*\([^,]+,\s*['"]([^'"]+)['"]\s*\)|['"]([^'"]+)['"])"#,
    )
    .expect("valid vite string alias regex")
});

static VITE_FIND_REGEX_EXACT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"find\s*:\s*/\^([^$()\r\n]+?)\$/\s*,\s*replacement\s*:\s*(?:(?:path\.)?resolve\s*\([^,]+,\s*['"]([^'"]+)['"]\s*\)|['"]([^'"]+)['"])"#,
    )
    .expect("valid vite exact regex alias")
});

static VITE_FIND_REGEX_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"find\s*:\s*/\^([^$()\r\n]+?)\\/\(\.\*\)\$/\s*,\s*replacement\s*:\s*`\$\{(?:path\.)?resolve\s*\([^,]+,\s*['"]([^'"]+)['"]\s*\)\}/\$1`"#,
    )
    .expect("valid vite prefix regex alias")
});

static VITE_OBJ_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"['"](@[^'"]*|~[^'"]*)['"]\s*:\s*(?:(?:path\.)?resolve\s*\([^,]+,\s*['"]([^'"]+)['"]\s*\)|['"](\./[^'"]+)['"])"#,
    )
    .expect("valid vite object alias regex")
});

fn unescape_regex_slashes(raw: &str) -> String {
    raw.replace(r"\/", "/")
}

fn push_vite_alias_pair(find: &str, repl: &str, out: &mut Vec<AliasRule>) {
    let clean_repl = repl.trim_start_matches("./").trim_end_matches('/');
    if clean_repl.is_empty() || find.is_empty() {
        return;
    }
    let clean_find = find.trim_end_matches('/');
    out.push(AliasRule::Exact {
        find: clean_find.to_string(),
        replacement: clean_repl.to_string(),
    });
    out.push(AliasRule::Prefix {
        prefix: format!("{clean_find}/"),
        replacement: format!("{clean_repl}/"),
    });
}

fn parse_vite_regex_aliases(text: &str, root_resolved: &Path, out: &mut Vec<AliasRule>) {
    for cap in VITE_FIND_REGEX_EXACT_RE.captures_iter(text) {
        let find = unescape_regex_slashes(&cap[1]);
        let raw_repl = cap
            .get(2)
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        if let Some(repl) = normalize_rel_under_root(root_resolved, raw_repl, root_resolved) {
            out.push(AliasRule::Exact {
                find,
                replacement: repl,
            });
        }
    }
    for cap in VITE_FIND_REGEX_PREFIX_RE.captures_iter(text) {
        let prefix_base = unescape_regex_slashes(&cap[1]);
        if let Some(repl) = normalize_rel_under_root(root_resolved, &cap[2], root_resolved) {
            out.push(AliasRule::Prefix {
                prefix: format!("{}/", prefix_base.trim_end_matches('/')),
                replacement: format!("{}/", repl.trim_end_matches('/')),
            });
        }
    }
}

fn parse_vite_string_aliases(text: &str, root_resolved: &Path, out: &mut Vec<AliasRule>) {
    for cap in VITE_FIND_STRING_RE.captures_iter(text) {
        let raw_repl = cap
            .get(2)
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        if let Some(repl) = normalize_rel_under_root(root_resolved, raw_repl, root_resolved) {
            push_vite_alias_pair(&cap[1], &repl, out);
        }
    }
    if text.contains("alias") {
        for cap in VITE_OBJ_ALIAS_RE.captures_iter(text) {
            let raw_repl = cap
                .get(2)
                .or_else(|| cap.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            if let Some(repl) = normalize_rel_under_root(root_resolved, raw_repl, root_resolved) {
                push_vite_alias_pair(&cap[1], &repl, out);
            }
        }
    }
}

/// Extract alias definitions from `vite.config.*` / `vitest.config.*` text.
pub fn parse_vite_config_aliases(text: &str, root_resolved: &Path, out: &mut Vec<AliasRule>) {
    parse_vite_regex_aliases(text, root_resolved, out);
    parse_vite_string_aliases(text, root_resolved, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "crapper_aliases_test_{name}_{}_{}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn strip_jsonc_handles_comments_strings_and_trailing_commas() {
        let raw = r#"{
            // comment with "quotes"
            "compilerOptions": {
                /* block comment */
                "paths": {
                    "@/*": ["./src/*"], // inline comment
                    "@url/*": ["https://example.com/*"],
                },
            }
        }"#;
        let stripped = strip_jsonc(raw);
        let parsed: Value = serde_json::from_str(&stripped).expect("valid json after strip");
        assert_eq!(parsed["compilerOptions"]["paths"]["@/*"][0], "./src/*");
        assert_eq!(
            parsed["compilerOptions"]["paths"]["@url/*"][0],
            "https://example.com/*"
        );
    }

    #[test]
    fn loads_tsconfig_references_and_vite_config_aliases_in_specificity_order() {
        let root = temp_dir("combo");
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "references": [{ "path": "./tsconfig.tests.json" }],
                "compilerOptions": {
                    "baseUrl": "./src",
                    "paths": {
                        "@/*": ["./renderer/src/*"],
                        "@domain": ["./domain/index.ts"],
                        "@domain/*": ["./domain/*"],
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.tests.json"),
            r#"{
                "compilerOptions": {
                    "paths": {
                        "@tests/*": ["./tests/*"]
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("vite.config.ts"),
            r#"
            const sharedTypeAliases = [
              { find: /^@shared-types\/ipc$/, replacement: resolve(rootDir, 'src/types/ipc.ts') },
              { find: /^@shared-types\/ipc\/(.*)$/, replacement: `${resolve(rootDir, 'src/types/ipc')}/$1` },
              { find: '@shared-types', replacement: resolve(rootDir, 'src/types') },
              { find: '@renderer', replacement: resolve(rootDir, 'src/renderer/src') },
            ]
            "#,
        )
        .unwrap();

        let table = AliasTable::load(&root);
        assert_eq!(table.base_urls(), &["src"]);
        assert_eq!(table.resolve_all("@domain"), vec!["src/domain/index.ts"]);
        assert_eq!(
            table.resolve_all("@domain/knowledge-base"),
            vec!["src/domain/knowledge-base"]
        );
        assert_eq!(
            table.resolve_all("@renderer/entities/account"),
            vec!["src/renderer/src/entities/account"]
        );
        assert_eq!(
            table.resolve_all("@/shared/lib/logger"),
            vec!["src/renderer/src/shared/lib/logger"]
        );
        assert_eq!(
            table.resolve_all("@tests/setup/node-runtime"),
            vec!["tests/setup/node-runtime"]
        );
        let ipc_exact = table.resolve_all("@shared-types/ipc");
        assert_eq!(
            ipc_exact.first().map(String::as_str),
            Some("src/types/ipc.ts")
        );
        let ipc_sub = table.resolve_all("@shared-types/ipc/foo");
        assert_eq!(
            ipc_sub.first().map(String::as_str),
            Some("src/types/ipc/foo")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_jsconfig_and_root_base_url() {
        let root = temp_dir("jsconfig");
        std::fs::write(
            root.join("jsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "~/*": ["./app/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let table = AliasTable::load(&root);
        assert_eq!(table.base_urls(), &[""]);
        assert_eq!(table.resolve_all("~/utils/date"), vec!["app/utils/date"]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
