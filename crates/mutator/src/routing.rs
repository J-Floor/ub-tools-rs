//! Test routing: tiered depth partitioning, baseline hit-probe per-test coverage routing,
//! and fastest-killer-first ordering across workers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use crate::path_util::{relative_posix, resolve_path};
use crate::probe::ProbePlan;
use crate::sources::DiscoverProvider;
use crate::vitest::{RouteSpec, SpecDiag};

/// Spec files partitioned by import-graph distance from the mutated target file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TieredSpecs {
    /// Depth-1 co-located or stem-matching direct spec(s) (e.g. `foo.spec.ts` for `foo.ts` / `foo.helpers.ts`).
    pub tier0_colocated: Vec<String>,
    /// Other depth-1 direct importer specs.
    pub tier1_direct: Vec<String>,
    /// Depth == 2 importer specs (1 hop through a direct importer).
    pub tier2_depth2: Vec<String>,
    /// Depth >= 3 transitive importer specs (often app-wide integration suites).
    pub tier3_deep: Vec<String>,
}

impl TieredSpecs {
    /// Return ordered non-empty escalation tiers up to unbounded depth: `[Tier0, Tier1, Tier2+Tier3]`.
    pub fn escalation_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = self.depth2_tiers();
        if !self.tier3_deep.is_empty() {
            if let Some(last) = tiers.last_mut()
                && !self.tier2_depth2.is_empty()
            {
                last.extend(self.tier3_deep.iter().cloned());
            } else {
                tiers.push(self.tier3_deep.clone());
            }
        }
        tiers
    }

    /// Return ordered non-empty escalation tiers capped at depth <= 2: `[Tier0, Tier1, Tier2(depth==2)]`.
    pub fn depth2_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = self.direct_tiers();
        if !self.tier2_depth2.is_empty() {
            tiers.push(self.tier2_depth2.clone());
        }
        tiers
    }

    /// Return ordered non-empty escalation tiers capped at depth <= 1: `[Tier0, Tier1]`.
    /// Falls back to depth==2 / deep if depth-1 is completely empty.
    pub fn direct_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = Vec::new();
        if !self.tier0_colocated.is_empty() {
            tiers.push(self.tier0_colocated.clone());
        }
        if !self.tier1_direct.is_empty() {
            tiers.push(self.tier1_direct.clone());
        }
        if tiers.is_empty() {
            if !self.tier2_depth2.is_empty() {
                tiers.push(self.tier2_depth2.clone());
            } else if !self.tier3_deep.is_empty() {
                tiers.push(self.tier3_deep.clone());
            }
        }
        tiers
    }
}

fn canonical_stem(path_str: &str) -> String {
    let file_name = path_str.rsplit('/').next().unwrap_or(path_str);
    let lower = file_name.to_ascii_lowercase();
    let no_ext = [
        ".spec.tsx",
        ".spec.ts",
        ".spec.jsx",
        ".spec.js",
        ".spec.mts",
        ".spec.mjs",
        ".test.tsx",
        ".test.ts",
        ".test.jsx",
        ".test.js",
        ".test.mts",
        ".test.mjs",
        ".tsx",
        ".ts",
        ".jsx",
        ".js",
        ".mts",
        ".mjs",
        ".vue",
    ]
    .iter()
    .find_map(|ext| lower.strip_suffix(ext))
    .unwrap_or(&lower);
    no_ext.to_string()
}

fn is_colocated_stem_match(source_rel: &str, spec_rel: &str) -> bool {
    let src_stem = canonical_stem(source_rel);
    let spec_stem = canonical_stem(spec_rel);
    if src_stem.is_empty() || spec_stem.is_empty() {
        return false;
    }
    if spec_stem == src_stem {
        return true;
    }
    // Match `foo.helpers.ts` -> `foo.spec.ts` or `foo.utils.ts` -> `foo.spec.ts`
    for suffix in [".helpers", ".helper", ".utils", ".util", "-helpers", "-utils"] {
        if let Some(base) = src_stem.strip_suffix(suffix)
            && spec_stem == base
        {
            return true;
        }
    }
    false
}

/// Partition test-file importers into Tier 0 (co-located direct), Tier 1 (other direct), and Tier 2 (transitive).
pub(crate) fn partition_tiered_specs<D: DiscoverProvider + ?Sized>(
    source_rel: &str,
    importers_depth: &HashMap<String, usize>,
    root: &Path,
    pkg_dir: &Path,
    discover: &D,
) -> TieredSpecs {
    let resolved_pkg = resolve_path(pkg_dir);
    let mut tier0 = BTreeSet::new();
    let mut tier1 = BTreeSet::new();
    let mut tier2 = BTreeSet::new();
    let mut tier3 = BTreeSet::new();

    for (rel, &depth) in importers_depth {
        let abs = root.join(rel);
        let Some(name) = abs.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !discover.is_test_filename(name) {
            continue;
        }
        let Some(pkg_rel) = relative_posix(&resolve_path(&abs), &resolved_pkg) else {
            continue;
        };
        if depth <= 1 {
            if is_colocated_stem_match(source_rel, &pkg_rel) {
                tier0.insert(pkg_rel);
            } else {
                tier1.insert(pkg_rel);
            }
        } else if depth == 2 {
            tier2.insert(pkg_rel);
        } else {
            tier3.insert(pkg_rel);
        }
    }

    TieredSpecs {
        tier0_colocated: tier0.into_iter().collect(),
        tier1_direct: tier1.into_iter().collect(),
        tier2_depth2: tier2.into_iter().collect(),
        tier3_deep: tier3.into_iter().collect(),
    }
}

/// Decision produced by `CoverageRouter` for executing one mutation site.
#[derive(Debug, Clone)]
pub(crate) enum SiteRoute {
    /// Run all specs in the current tier (shortest-first, with last-killer promoted).
    AllInTier,
    /// Probe confirmed zero tests in this tier reached this site -> skip execution (survived this tier).
    NotCoveredInTier,
    /// Run ONLY these specific covering specs / test IDs, ordered shortest-first + last-killer-first.
    Scoped(Vec<RouteSpec>),
}

/// Per-tier routing table built from baseline hit-probe diagnostics + shared last-killer promotion.
pub(crate) struct CoverageRouter {
    /// Ordered shortest-first route per selected site index (or `None` = unprobed -> AllInTier).
    site_routes: Vec<Option<Vec<RouteSpec>>>,
    /// Shortest-first list of all specs observed in baseline (used when `AllInTier` has a promoted killer).
    all_specs_ordered: Vec<String>,
    /// Whether the probe collected at least one hit across the file (guards against broken/mocked probes).
    probe_active: bool,
    /// Last spec that killed a mutant in this tier (shared across parallel workers).
    last_killer_spec: Mutex<Option<String>>,
}

fn sort_spec_diags(diagnostics: &[SpecDiag]) -> Vec<&SpecDiag> {
    let mut sorted: Vec<&SpecDiag> = diagnostics.iter().collect();
    sorted.sort_by(|a, b| {
        a.duration_ms
            .partial_cmp(&b.duration_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    sorted
}

fn any_file_probe_hit(plan: &ProbePlan, sorted_diags: &[&SpecDiag]) -> bool {
    let owned_ids: HashSet<usize> = plan.site_probe_ids.iter().flatten().copied().collect();
    if owned_ids.is_empty() {
        return false;
    }
    sorted_diags.iter().any(|diag| {
        diag.module_hits.iter().any(|id| owned_ids.contains(id))
            || diag
                .tests
                .iter()
                .any(|t| t.hits.iter().any(|id| owned_ids.contains(id)))
    })
}

fn route_for_spec_diag(diag: &SpecDiag, probe_id: usize) -> Option<RouteSpec> {
    let hit_at_module_load = diag.module_hits.contains(&probe_id);
    let mut matching_tests: Vec<(&str, f64)> = diag
        .tests
        .iter()
        .filter(|t| !t.id.is_empty() && t.hits.contains(&probe_id))
        .map(|t| (t.id.as_str(), t.duration_ms))
        .collect();
    if !hit_at_module_load && matching_tests.is_empty() {
        return None;
    }
    if diag.has_concurrent || hit_at_module_load {
        return Some(RouteSpec {
            rel_path: diag.rel_path.clone(),
            test_ids: Vec::new(),
        });
    }
    matching_tests.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    let all_tests_covered = !diag.tests.is_empty() && matching_tests.len() >= diag.tests.len();
    Some(RouteSpec {
        rel_path: diag.rel_path.clone(),
        test_ids: if all_tests_covered {
            Vec::new()
        } else {
            matching_tests.into_iter().map(|(id, _)| id.to_string()).collect()
        },
    })
}

impl CoverageRouter {
    /// Build a per-test shortest-first routing table from baseline `SpecDiag`s and `ProbePlan`.
    pub fn build(probe_plan: Option<&ProbePlan>, diagnostics: &[SpecDiag]) -> Self {
        let sorted_diags = sort_spec_diags(diagnostics);
        let all_specs_ordered: Vec<String> = sorted_diags.iter().map(|d| d.rel_path.clone()).collect();
        let Some(plan) = probe_plan else {
            return Self::inactive(Vec::new(), all_specs_ordered);
        };
        if sorted_diags.is_empty() || !any_file_probe_hit(plan, &sorted_diags) {
            return Self::inactive(vec![None; plan.site_probe_ids.len()], all_specs_ordered);
        }
        let site_routes = plan
            .site_probe_ids
            .iter()
            .map(|&opt_id| {
                opt_id.map(|probe_id| {
                    sorted_diags
                        .iter()
                        .filter_map(|diag| route_for_spec_diag(diag, probe_id))
                        .collect()
                })
            })
            .collect();
        Self {
            site_routes,
            all_specs_ordered,
            probe_active: true,
            last_killer_spec: Mutex::new(None),
        }
    }

    fn inactive(site_routes: Vec<Option<Vec<RouteSpec>>>, all_specs_ordered: Vec<String>) -> Self {
        Self {
            site_routes,
            all_specs_ordered,
            probe_active: false,
            last_killer_spec: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn is_probe_active(&self) -> bool {
        self.probe_active
    }

    /// Record the spec that killed a mutant so subsequent sites try it first (when it covers them).
    pub fn record_killer(&self, spec_rel: &str) {
        if let Ok(mut guard) = self.last_killer_spec.lock() {
            *guard = Some(spec_rel.to_string());
        }
    }

    /// Compute the ordered route for site index `site_idx`, promoting `last_killer_spec` when applicable.
    pub fn route_for_site(&self, site_idx: usize) -> SiteRoute {
        let killer = self
            .last_killer_spec
            .lock()
            .ok()
            .and_then(|g| g.clone());

        if !self.probe_active {
            if let Some(k) = killer
                && self.all_specs_ordered.len() > 1
                && self.all_specs_ordered.iter().any(|s| same_rel(s, &k))
            {
                let mut ordered: Vec<RouteSpec> = Vec::with_capacity(self.all_specs_ordered.len());
                ordered.push(RouteSpec {
                    rel_path: k.clone(),
                    test_ids: Vec::new(),
                });
                for s in &self.all_specs_ordered {
                    if !same_rel(s, &k) {
                        ordered.push(RouteSpec {
                            rel_path: s.clone(),
                            test_ids: Vec::new(),
                        });
                    }
                }
                return SiteRoute::Scoped(ordered);
            }
            return SiteRoute::AllInTier;
        }

        let Some(Some(base_routes)) = self.site_routes.get(site_idx) else {
            return SiteRoute::AllInTier;
        };
        if base_routes.is_empty() {
            return SiteRoute::NotCoveredInTier;
        }
        let mut routes = base_routes.clone();
        if let Some(k) = killer
            && let Some(pos) = routes.iter().position(|r| same_rel(&r.rel_path, &k))
            && pos > 0
        {
            let picked = routes.remove(pos);
            routes.insert(0, picked);
        }
        SiteRoute::Scoped(routes)
    }
}

fn same_rel(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vitest::TestCaseDiag;

    struct DummyDiscover;
    impl DiscoverProvider for DummyDiscover {
        fn language_of(&self, _path: &Path) -> Option<&'static str> {
            Some("typescript")
        }
        fn is_test_filename(&self, file_name: &str) -> bool {
            file_name.ends_with(".spec.ts")
        }
        fn skip_dirs(&self) -> &[&str] {
            &[]
        }
        fn test_dirs(&self) -> &[&str] {
            &[]
        }
    }

    #[test]
    fn partitions_colocated_direct_and_transitive_specs() {
        let root = std::env::temp_dir().join(format!("mutator_routing_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut depths = HashMap::new();
        depths.insert("src/stores/__tests__/blacklist.spec.ts".into(), 1);
        depths.insert("src/composables/__tests__/other.spec.ts".into(), 1);
        depths.insert("src/pages/__tests__/app.spec.ts".into(), 3);
        depths.insert("src/composables/other.ts".into(), 1);

        let tiered = partition_tiered_specs(
            "src/stores/blacklist.ts",
            &depths,
            &root,
            &root,
            &DummyDiscover,
        );
        assert_eq!(tiered.tier0_colocated, vec!["src/stores/__tests__/blacklist.spec.ts"]);
        assert_eq!(tiered.tier1_direct, vec!["src/composables/__tests__/other.spec.ts"]);
        assert!(tiered.tier2_depth2.is_empty());
        assert_eq!(tiered.tier3_deep, vec!["src/pages/__tests__/app.spec.ts"]);
        assert_eq!(tiered.escalation_tiers().len(), 3);
        assert_eq!(tiered.depth2_tiers().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn router_orders_shortest_first_and_promotes_last_killer() {
        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(0), Some(1), Some(2)],
            probe_count: 3,
        };
        let diags = vec![
            SpecDiag {
                rel_path: "slow.spec.ts".into(),
                duration_ms: 500.0,
                has_concurrent: false,
                module_hits: vec![],
                tests: vec![
                    TestCaseDiag {
                        id: "s_0".into(),
                        duration_ms: 300.0,
                        hits: vec![0, 1],
                    },
                    TestCaseDiag {
                        id: "s_1".into(),
                        duration_ms: 200.0,
                        hits: vec![],
                    },
                ],
            },
            SpecDiag {
                rel_path: "fast.spec.ts".into(),
                duration_ms: 20.0,
                has_concurrent: false,
                module_hits: vec![],
                tests: vec![
                    TestCaseDiag {
                        id: "f_0".into(),
                        duration_ms: 15.0,
                        hits: vec![0],
                    },
                    TestCaseDiag {
                        id: "f_1".into(),
                        duration_ms: 5.0,
                        hits: vec![0],
                    },
                ],
            },
        ];

        let router = CoverageRouter::build(Some(&plan), &diags);
        assert!(router.is_probe_active());

        // Site 0 covered by fast (all tests -> empty test_ids) and slow (only s_0). Fast comes first!
        match router.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 2);
                assert_eq!(routes[0].rel_path, "fast.spec.ts");
                assert!(routes[0].test_ids.is_empty());
                assert_eq!(routes[1].rel_path, "slow.spec.ts");
                assert_eq!(routes[1].test_ids, vec!["s_0"]);
            }
            other => panic!("unexpected route: {other:?}"),
        }

        // Site 1 covered only by slow.spec.ts test s_0.
        match router.route_for_site(1) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 1);
                assert_eq!(routes[0].rel_path, "slow.spec.ts");
                assert_eq!(routes[0].test_ids, vec!["s_0"]);
            }
            other => panic!("unexpected route: {other:?}"),
        }

        // Site 2 never hit in baseline -> NotCoveredInTier!
        assert!(matches!(router.route_for_site(2), SiteRoute::NotCoveredInTier));

        // Promote slow.spec.ts as killer -> now site 0 tries slow.spec.ts first!
        router.record_killer("slow.spec.ts");
        match router.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes[0].rel_path, "slow.spec.ts");
                assert_eq!(routes[1].rel_path, "fast.spec.ts");
            }
            other => panic!("unexpected route: {other:?}"),
        }
    }
}
