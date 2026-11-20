//! Shikumi's benchmark harness: fixture generators, the Cargo baseline runner and the result
//! record every executor measures itself with.

pub mod backend;
pub mod bar;
pub mod baseline;
pub mod cargo_path;
pub mod compare;
pub mod counts;
pub mod fixture;
pub mod identity;
pub mod measure;
pub mod nix;
pub mod overhead;
pub mod placement;
pub mod record;
pub mod steps;
pub mod store;
pub mod traces;
pub mod verdict;

mod rng;

/// the benchmark contracts' schemas, by the path each is tracked under from the repository's
/// root.
pub fn schemas() -> [(&'static str, schemars::Schema); 4] {
    [
        ("bench/schema/record.schema.json", record::record_schema()),
        ("bench/schema/counts.schema.json", counts::counts_schema()),
        (
            "bench/schema/cargo-path.schema.json",
            cargo_path::cargo_path_schema(),
        ),
        (
            "bench/schema/overhead-units.schema.json",
            fixture::overhead::unit_graph_schema(),
        ),
    ]
}

/// every schema Shikumi publishes, the benchmark contracts' and the build trace's, which its own
/// crate renders and checks.
pub fn published() -> impl Iterator<Item = (&'static str, schemars::Schema)> {
    schemas()
        .into_iter()
        .chain([(shikumi_trace::SCHEMA_PATH, shikumi_trace::line_schema())])
}

#[cfg(test)]
mod tests {
    // the tracked benchmark schemas are generated from the types; this fails when one drifts, and
    // `shikumi-bench schema --write .` from the repository's root regenerates them.
    #[test]
    fn tracked_schemas_match_the_types() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (path, schema) in super::schemas() {
            let tracked = std::fs::read_to_string(root.join(path))
                .unwrap_or_else(|e| panic!("reading {path}: {e}"));
            assert!(
                tracked == shikumi_contract::render_json(&schema),
                "{path} is stale; run `shikumi-bench schema --write .` from the repository's root"
            );
        }
    }
}
