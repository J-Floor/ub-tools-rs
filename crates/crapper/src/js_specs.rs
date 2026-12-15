//! Reverse JS/TS/Vue import graph and scoped Vitest spec discovery.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rayon::prelude::*;
use regex::Regex;
use walkdir::WalkDir;

use crate::aliases::AliasTable;
use crate::discover::{SKIP_DIRS, is_test_file, language_of};
use crate::path_util::{lookup_key, relative_posix, resolve_path, to_posix};

const MAX_SCOPED_SPECS: usize = 30;

const JS_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue",
];

const JS_SCRIPT_TO_TS: &[(&str, &[&str])] = &[
    (".js", &[".ts", ".tsx", ".js"]),
    (".jsx", &[".tsx", ".ts", ".jsx"]),
    (".mjs", &[".mts", ".mjs"]),
    (".cjs", &[".cts", ".cjs"]),
];

static SPECIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:from|import|require|vi\s*\.\s*(?:do)?[Mm]ock)\s*\(?\s*['"]([^'"]+)['"]"#)
        .expect("valid JS specifier regex")
});

fn is_js_or_vue(path: &Path) -> bool {
    matches!(language_of(path), Some("typescript") | Some("vue"))
}

fn collect_js_files(root_resolved: &Path) -> Vec<(PathBuf, String)> {
    let walker = WalkDir::new(root_resolved)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_str().unwrap_or("");
                return !SKIP_DIRS.contains(&name);
            }
            true
        });

    let mut out = Vec::new();
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_js_or_vue(path) {
            continue;
        }
        if let Some(rel) = path.strip_prefix(root_resolved).ok().map(to_posix) {
            out.push((path.to_path_buf(), rel));
        }
    }
    out
}

fn resolve_relative_posix(parent_rel: &str, spec: &str) -> Option<String> {
    let mut parts: Vec<&str> = if parent_rel.is_empty() {
        Vec::new()
    } else {
        parent_rel.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in spec.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn resolve_js_extension_alias(clean: &str, canonical: &HashMap<String, String>) -> Option<String> {
    for (js_ext, ts_exts) in JS_SCRIPT_TO_TS {
        let Some(stem) = clean.strip_suffix(js_ext) else {
            continue;
        };
        for ts_ext in *ts_exts {
            if let Some(hit) = canonical.get(&lookup_key(&format!("{stem}{ts_ext}"))) {
                return Some(hit.clone());
            }
        }
    }
    None
}

fn resolve_candidate(raw: &str, canonical: &HashMap<String, String>) -> Option<String> {
    let clean = raw.trim_start_matches("./").trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }
    if let Some(hit) = canonical.get(&lookup_key(clean)) {
        return Some(hit.clone());
    }
    if let Some(hit) = resolve_js_extension_alias(clean, canonical) {
        return Some(hit);
    }
    for ext in JS_EXTENSIONS {
        if let Some(hit) = canonical.get(&lookup_key(&format!("{clean}{ext}"))) {
            return Some(hit.clone());
        }
        if let Some(hit) = canonical.get(&lookup_key(&format!("{clean}/index{ext}"))) {
            return Some(hit.clone());
        }
    }
    None
}

fn resolve_specifier(
    parent_rel: &str,
    spec: &str,
    canonical: &HashMap<String, String>,
    aliases: &AliasTable,
) -> Option<String> {
    let spec = spec.split(['?', '#']).next().unwrap_or(spec);
    if spec.starts_with('.') {
        let cand = resolve_relative_posix(parent_rel, spec)?;
        return resolve_candidate(&cand, canonical);
    }
    for mapped in aliases.resolve_all(spec) {
        if let Some(hit) = resolve_candidate(&mapped, canonical) {
            return Some(hit);
        }
    }
    for base in aliases.base_urls() {
        let cand = if base.is_empty() {
            spec.to_string()
        } else {
            format!("{base}/{spec}")
        };
        if let Some(hit) = resolve_candidate(&cand, canonical) {
            return Some(hit);
        }
    }
    None
}

fn build_reverse_graph(
    root_resolved: &Path,
    files: &[(PathBuf, String)],
    canonical: &HashMap<String, String>,
    aliases: &AliasTable,
) -> HashMap<String, Vec<String>> {
    let edges: Vec<(String, Vec<String>)> = files
        .par_iter()
        .filter_map(|(path, rel)| {
            let text = std::fs::read_to_string(path).ok()?;
            let parent_rel = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let mut imported = Vec::new();
            for cap in SPECIFIER_RE.captures_iter(&text) {
                let spec = &cap[1];
                if let Some(target) = resolve_specifier(parent_rel, spec, canonical, aliases)
                    && target != *rel
                    && !imported.contains(&target)
                {
                    imported.push(target);
                }
            }
            Some((rel.clone(), imported))
        })
        .collect();

    let mut reverse: HashMap<String, Vec<String>> = HashMap::with_capacity(edges.len());
    for (importer, imported) in edges {
        for target in imported {
            reverse.entry(target).or_default().push(importer.clone());
        }
    }
    let _ = root_resolved;
    reverse
}

fn bfs_importer_depths(
    seeds: &[String],
    reverse: &HashMap<String, Vec<String>>,
    max_depth: usize,
) -> HashMap<String, usize> {
    let mut visited: HashMap<String, usize> = HashMap::new();
    let mut queue = VecDeque::new();
    for seed in seeds {
        if !visited.contains_key(seed) {
            visited.insert(seed.clone(), 0);
            queue.push_back((seed.clone(), 0usize));
        }
    }
    while let Some((node, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let Some(importers) = reverse.get(&node) else {
            continue;
        };
        for imp in importers {
            if !visited.contains_key(imp) {
                visited.insert(imp.clone(), depth + 1);
                queue.push_back((imp.clone(), depth + 1));
            }
        }
    }
    visited
}

fn partition_specs_by_depth(
    depths: &HashMap<String, usize>,
    root_resolved: &Path,
    package_resolved: &Path,
) -> (Vec<String>, Vec<String>) {
    let mut depth1 = BTreeSet::new();
    let mut depth2 = BTreeSet::new();
    for (rel, &depth) in depths {
        let abs = root_resolved.join(rel);
        if !is_test_file(&abs) {
            continue;
        }
        let Some(pkg_rel) = relative_posix(&abs, package_resolved) else {
            continue;
        };
        if depth <= 1 {
            depth1.insert(pkg_rel.clone());
        }
        if depth <= 2 {
            depth2.insert(pkg_rel);
        }
    }
    (depth1.into_iter().collect(), depth2.into_iter().collect())
}

/// Find Vitest/Vite+ test specs importing `target_files` (up to depth 2 if bounded).
pub(crate) fn scoped_vitest_specs(
    root: &Path,
    package: &Path,
    target_files: &[PathBuf],
) -> Vec<String> {
    let root_resolved = resolve_path(root);
    let package_resolved = resolve_path(package);
    let files = collect_js_files(&root_resolved);
    if files.is_empty() {
        return Vec::new();
    }

    let mut canonical = HashMap::with_capacity(files.len());
    for (_, rel) in &files {
        canonical.insert(lookup_key(rel), rel.clone());
    }

    let seeds: Vec<String> = target_files
        .iter()
        .filter(|p| is_js_or_vue(p))
        .filter_map(|p| relative_posix(p, &root_resolved))
        .filter_map(|rel| canonical.get(&lookup_key(&rel)).cloned())
        .collect();
    if seeds.is_empty() {
        return Vec::new();
    }

    let aliases = AliasTable::load(&root_resolved);
    let reverse = build_reverse_graph(&root_resolved, &files, &canonical, &aliases);
    let depths = bfs_importer_depths(&seeds, &reverse, 2);
    let (depth1, depth2) = partition_specs_by_depth(&depths, &root_resolved, &package_resolved);

    if (1..=MAX_SCOPED_SPECS).contains(&depth2.len()) {
        return depth2;
    }
    if (1..=MAX_SCOPED_SPECS).contains(&depth1.len()) {
        return depth1;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "crapper_js_specs_{name}_{}_{}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn finds_specs_through_aliases_and_barrels_and_prefers_depth1_on_fanout() {
        let root = temp_dir("fanout");
        write_file(
            &root.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
        );
        write_file(&root.join("src/leaf.ts"), "export const leaf = 1;\n");
        write_file(
            &root.join("src/mid.ts"),
            "export { leaf } from '@/leaf';\n",
        );
        write_file(
            &root.join("tests/direct.test.ts"),
            "import { leaf } from '@/leaf';\n",
        );
        write_file(
            &root.join("tests/via_mid.test.ts"),
            "import { leaf } from '@/mid';\n",
        );

        let specs = scoped_vitest_specs(&root, &root, &[root.join("src/leaf.ts")]);
        assert_eq!(
            specs,
            vec!["tests/direct.test.ts", "tests/via_mid.test.ts"]
        );

        // Create >30 depth-2 specs so depth-2 overflows and falls back to depth-1.
        for i in 0..32 {
            write_file(
                &root.join(format!("tests/extra_{i:02}.test.ts")),
                "import { leaf } from '@/mid';\n",
            );
        }
        let narrowed = scoped_vitest_specs(&root, &root, &[root.join("src/leaf.ts")]);
        assert_eq!(narrowed, vec!["tests/direct.test.ts"]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
