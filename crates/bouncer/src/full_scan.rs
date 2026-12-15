//! Single-pass `--full` execution combining `guard` scanning and `RepoIndex` extraction.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rayon::prelude::*;
use ub_runtime::FileStamp;

use crate::discover::RepoFile;
use crate::exports::extract_exports_from_units;
use crate::guard::{
    CachedGuardEntry, guard_cache_path, load_guard_cache, save_guard_cache, scan_source_with_units,
};
use crate::imports::{ProjectResolver, extract_imports_from_units};
use crate::index::{RepoIndex, index_cache_path, load_index_cache, save_index_cache};
use crate::model::{Finding, IndexedFile};
use crate::parser::parse_units;

/// Combined output of a single-pass full repository scan (`guard` + `RepoIndex`).
pub struct FullScanResult {
    pub guard_findings: Vec<Finding>,
    pub guard_hits: usize,
    pub guard_misses: usize,
    pub index: RepoIndex,
}

struct CombinedFileItem {
    rel: String,
    stamp: Option<FileStamp>,
    guard_findings: Vec<Finding>,
    guard_miss: bool,
    indexed: IndexedFile,
    index_miss: bool,
}

fn empty_stamp() -> FileStamp {
    FileStamp {
        mtime_ns: 0,
        size: 0,
        extra_mtime_ns: 0,
        extra_size: 0,
    }
}

fn scan_single_file(
    rf: &RepoFile,
    use_cache: bool,
    guard_prior: &HashMap<String, CachedGuardEntry>,
    index_prior: &HashMap<String, IndexedFile>,
) -> CombinedFileItem {
    let stamp = if use_cache {
        FileStamp::from_paths(&rf.abs_path, 0, 0)
    } else {
        None
    };

    let guard_hit = stamp.and_then(|st| {
        guard_prior
            .get(&rf.rel_posix)
            .filter(|c| c.stamp == st)
            .map(|c| c.findings.clone())
    });
    let index_hit = stamp.and_then(|st| {
        index_prior
            .get(&rf.rel_posix)
            .filter(|c| c.stamp == st)
            .cloned()
    });

    if let (Some(gf), Some(idx)) = (guard_hit.as_ref(), index_hit.as_ref()) {
        return CombinedFileItem {
            rel: rf.rel_posix.clone(),
            stamp,
            guard_findings: gf.clone(),
            guard_miss: false,
            indexed: idx.clone(),
            index_miss: false,
        };
    }

    let source = std::fs::read_to_string(&rf.abs_path).unwrap_or_default();
    let units = parse_units(&source, rf.language, &rf.rel_posix);

    let (guard_findings, guard_miss) = match guard_hit {
        Some(cached) => (cached, false),
        None => (
            scan_source_with_units(&source, &units, rf, false).0,
            true,
        ),
    };

    let (indexed, index_miss) = match index_hit {
        Some(cached) => (cached, false),
        None => (
            IndexedFile {
                rel_posix: rf.rel_posix.clone(),
                language: rf.language.to_string(),
                is_test: rf.is_test,
                stamp: stamp.unwrap_or_else(empty_stamp),
                raw_imports: extract_imports_from_units(&units, &source),
                exports: extract_exports_from_units(&units, &source),
            },
            true,
        ),
    };

    CombinedFileItem {
        rel: rf.rel_posix.clone(),
        stamp,
        guard_findings,
        guard_miss,
        indexed,
        index_miss,
    }
}

fn collect_combined_outputs(
    rows: Vec<CombinedFileItem>,
    guard_path: Option<&Path>,
    index_path: Option<&Path>,
    write_guard: bool,
    write_index: bool,
) -> (Vec<Finding>, HashMap<String, IndexedFile>) {
    let mut guard_findings = Vec::new();
    let mut guard_cache_map = BTreeMap::new();
    let mut index_cache_map = BTreeMap::new();
    let mut indexed = HashMap::with_capacity(rows.len());

    for row in rows {
        if write_guard && let Some(st) = row.stamp {
            guard_cache_map.insert(
                row.rel.clone(),
                CachedGuardEntry {
                    stamp: st,
                    findings: row.guard_findings.clone(),
                },
            );
        }
        if write_index {
            index_cache_map.insert(row.rel.clone(), row.indexed.clone());
        }
        guard_findings.extend(row.guard_findings);
        indexed.insert(row.rel, row.indexed);
    }

    if let Some(path) = guard_path.filter(|_| write_guard) {
        save_guard_cache(path, &guard_cache_map);
    }
    if let Some(path) = index_path.filter(|_| write_index) {
        save_index_cache(path, &index_cache_map);
    }
    (guard_findings, indexed)
}

/// Read and parse each repository file once to produce both `guard` findings and a `RepoIndex`.
pub fn run_full_combined(root: &Path, files: Vec<RepoFile>, use_cache: bool) -> FullScanResult {
    let resolver = ProjectResolver::load(root, &files);
    let guard_path = use_cache.then(|| guard_cache_path(root));
    let index_path = use_cache.then(|| index_cache_path(root));
    let guard_prior = guard_path.as_deref().map(load_guard_cache).unwrap_or_default();
    let index_prior = index_path.as_deref().map(load_index_cache).unwrap_or_default();

    let rows: Vec<CombinedFileItem> = files
        .par_iter()
        .map(|rf| scan_single_file(rf, use_cache, &guard_prior, &index_prior))
        .collect();

    let guard_hits = rows.iter().filter(|r| !r.guard_miss).count();
    let guard_misses = rows.len().saturating_sub(guard_hits);
    let index_hits = rows.iter().filter(|r| !r.index_miss).count();
    let index_misses = rows.len().saturating_sub(index_hits);
    let cacheable_count = rows.iter().filter(|r| r.stamp.is_some()).count();

    let mut file_map = BTreeMap::new();
    for rf in files {
        file_map.insert(rf.rel_posix.clone(), rf);
    }

    let write_guard =
        guard_path.is_some() && (guard_misses > 0 || guard_prior.len() != cacheable_count);
    let write_index = index_path.is_some() && (index_misses > 0 || index_prior.len() != rows.len());
    let (guard_findings, indexed) = collect_combined_outputs(
        rows,
        guard_path.as_deref(),
        index_path.as_deref(),
        write_guard,
        write_index,
    );

    let index = RepoIndex::from_parsed(resolver, file_map, indexed, index_hits, index_misses);
    FullScanResult {
        guard_findings,
        guard_hits,
        guard_misses,
        index,
    }
}
