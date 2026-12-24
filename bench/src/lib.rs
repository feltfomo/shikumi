//! Shikumi's benchmark harness: the bar and its verdict, the readings around a build, and the
//! contracts they're written in. docs/architecture/bench.md says how they fit together, and which
//! generators are the harness's own.

#[cfg(test)]
mod trace_text;

pub mod admission_waits;
pub mod backend;
pub mod bar;
pub mod baseline;
pub mod beside;
pub mod beside_lead;
pub mod built;
pub mod cargo_path;
pub mod checkpoints;
pub mod compare;
pub mod cores;
pub mod counts;
pub mod daemon_waits;
pub mod downloads;
pub mod faults;
pub mod fixture;
pub mod frames;
pub mod identity;
pub mod late;
mod layout;
pub mod load;
pub mod measure;
pub mod memory_fs;
pub mod nix;
pub mod overhead;
pub mod owners;
pub mod per_unit;
pub mod perf_data;
pub mod placement;
pub mod progress;
pub mod record;
pub mod retired;
pub mod rustc_runs;
pub mod seed_waits;
pub mod session_files;
pub mod step_parts;
pub mod steps;
pub mod store;
pub mod structure;
pub mod table;
pub mod tail;
pub mod trace_cost;
pub mod traces;
pub mod units;
pub mod user_symbols;
pub mod verdict;

/// `bytes` in MiB, as every reading prints a size.
pub(crate) fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 20)
}

/// `ns` in milliseconds, as every reading prints a time.
pub(crate) fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

/// a millisecond, in the nanoseconds every trace and record keeps its times in.
pub const MS: u64 = 1_000_000;

/// `n` milliseconds in nanoseconds, the unit the tests write a trace's times in.
#[cfg(test)]
pub(crate) fn ms_ns(n: u64) -> u64 {
    n * MS
}

/// the benchmark contracts' schemas, by the path each is tracked under from the repository's
/// root.
pub fn schemas() -> [(&'static str, schemars::Schema); 6] {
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
        ("bench/schema/cores.schema.json", cores::cores_schema()),
        (
            "bench/schema/session-manifest.schema.json",
            session_files::manifest_schema(),
        ),
    ]
}

/// every schema this harness writes: the benchmark contracts', and those of the build trace, its
/// journal and a build's own word, which their own crates render and check.
pub fn published() -> impl Iterator<Item = (&'static str, schemars::Schema)> {
    schemas().into_iter().chain([
        (shikumi_trace::SCHEMA_PATH, shikumi_trace::line_schema()),
        (
            shikumi_trace::JOURNAL_SCHEMA_PATH,
            shikumi_trace::journal_schema(),
        ),
        (
            shikumi_action::word::SCHEMA_PATH,
            shikumi_action::word::word_schema(),
        ),
    ])
}

#[cfg(test)]
mod tests {
    /// the version a contract's schema holds it to, `major.minor`: its `major` const and the
    /// newest `minor` it reads, a const or, for a reader of older minors too, a maximum.
    fn version_of(schema: &serde_json::Value) -> Option<String> {
        if let Some(object) = schema.as_object() {
            if let (Some(major), Some(minor)) = (
                object.get("major").and_then(|major| major.get("const")),
                object
                    .get("minor")
                    .and_then(|minor| minor.get("const").or_else(|| minor.get("maximum"))),
            ) {
                return Some(format!("{major}.{minor}"));
            }
            return object.values().find_map(version_of);
        }
        schema.as_array()?.iter().find_map(version_of)
    }

    /// each tracked schema's row as the README's table names it: its file and its version.
    fn rows() -> Vec<String> {
        super::schemas()
            .into_iter()
            .filter_map(|(path, schema)| {
                let file = path.rsplit('/').next().expect("a path names a file");
                let version = version_of(&serde_json::to_value(&schema).ok()?)?;
                Some(format!("| `{file}` | {version} |"))
            })
            .collect()
    }

    /// the contracts `readme`'s table names at a version other than their schema's, each as
    /// what it should say.
    fn stale_rows(readme: &str) -> Vec<String> {
        rows()
            .into_iter()
            .filter(|row| !readme.contains(row))
            .collect()
    }

    // the bench's pages name each contract's version as its schema holds it: the README's table
    // a row per tracked schema, and the record's and the cores record's pages their own.
    #[test]
    fn the_pages_name_each_contract_s_version_as_its_schema_holds_it() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/bench");
        let read = |page: &str| std::fs::read_to_string(root.join(page)).unwrap();
        assert_eq!(stale_rows(&read("README.md")), Vec::<String>::new());
        let version = |schema: schemars::Schema| {
            version_of(&serde_json::to_value(schema).unwrap()).expect("a contract has a version")
        };
        let record = format!("at version {}", version(super::record::record_schema()));
        assert!(
            read("fixtures.md").contains(&record),
            "fixtures.md: {record}"
        );
        let cores = format!("at version {}", version(super::cores::cores_schema()));
        assert!(
            read("measurements.md").contains(&cores),
            "measurements.md: {cores}"
        );
    }

    // a table naming every contract at its schema's version names none, and one naming the
    // record at a planted wrong version has that row named.
    #[test]
    fn a_planted_wrong_version_in_the_table_is_named() {
        let table = rows().join("\n");
        assert_eq!(stale_rows(&table), Vec::<String>::new());
        let schema = serde_json::to_value(super::record::record_schema()).unwrap();
        let row = format!(
            "| `record.schema.json` | {} |",
            version_of(&schema).unwrap()
        );
        let planted = table.replace(&row, "| `record.schema.json` | 0.1 |");
        assert_eq!(stale_rows(&planted), [row]);
    }

    use serde_json::{Value, json};

    // the keywords the walk passes over, because they annotate a schema or bound a value rather
    // than say which fields a document holds. a keyword it neither reads nor passes over fails
    // the walk, so a schema can't pass for using one it doesn't read.
    const VALUE_BOUNDS: &[&str] = &[
        "$schema",
        "$defs",
        "title",
        "description",
        "default",
        "format",
        "pattern",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "uniqueItems",
        "propertyNames",
    ];

    /// whether `value` has the shape `schema` gives it: its types, constants, fields required and
    /// fields allowed. its value bounds are left to the drift and per-contract tests. it's written
    /// here rather than taken from a validator crate because the ones that check draft 2020-12
    /// bring dozens of crates for this one test, a second major of `syn` or `fancy-regex` among
    /// them, while the shapes schemars generates need a dozen keywords.
    fn shaped(value: &Value, schema: &Value, root: &Value) -> Result<(), String> {
        let schema = match schema {
            Value::Bool(true) => return Ok(()),
            Value::Bool(false) => return Err("the schema allows nothing here".to_owned()),
            Value::Object(schema) => schema,
            other => panic!("{other} isn't a schema"),
        };
        for (keyword, rule) in schema {
            match keyword.as_str() {
                "$ref" => {
                    let name = rule
                        .as_str()
                        .and_then(|reference| reference.strip_prefix("#/$defs/"))
                        .unwrap_or_else(|| panic!("{rule} isn't a reference into $defs"));
                    shaped(value, &root["$defs"][name], root)
                        .map_err(|e| format!("{name}: {e}"))?;
                }
                "oneOf" | "anyOf" => {
                    let results: Vec<Result<(), String>> = rule
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|branch| shaped(value, branch, root))
                        .collect();
                    let met = results.iter().filter(|result| result.is_ok()).count();
                    if met == 0 || (keyword == "oneOf" && met > 1) {
                        let misses: Vec<String> =
                            results.into_iter().filter_map(Result::err).collect();
                        return Err(format!("{met} of {keyword} met: {misses:?}"));
                    }
                }
                "allOf" => {
                    for branch in rule.as_array().unwrap() {
                        shaped(value, branch, root)?;
                    }
                }
                "const" => {
                    if value != rule {
                        return Err(format!("{value} isn't {rule}"));
                    }
                }
                "enum" => {
                    if !rule.as_array().unwrap().contains(value) {
                        return Err(format!("{value} isn't one of {rule}"));
                    }
                }
                "type" => {
                    let is = |name: &Value| match name.as_str().unwrap() {
                        "null" => value.is_null(),
                        "boolean" => value.is_boolean(),
                        "integer" => value.is_i64() || value.is_u64(),
                        "number" => value.is_number(),
                        "string" => value.is_string(),
                        "array" => value.is_array(),
                        "object" => value.is_object(),
                        other => panic!("{other} isn't a JSON type"),
                    };
                    let met = match rule {
                        Value::Array(names) => names.iter().any(is),
                        name => is(name),
                    };
                    if !met {
                        return Err(format!("{value} isn't of type {rule}"));
                    }
                }
                "properties" | "additionalProperties" => {
                    let Some(object) = value.as_object() else {
                        continue;
                    };
                    for (name, field) in object {
                        let declared = schema
                            .get("properties")
                            .and_then(|properties| properties.get(name));
                        let field_schema = match (keyword.as_str(), declared) {
                            ("properties", Some(declared)) => declared,
                            ("additionalProperties", None) => rule,
                            _ => continue,
                        };
                        shaped(field, field_schema, root).map_err(|e| format!("{name}: {e}"))?;
                    }
                }
                "required" => {
                    if let Some(object) = value.as_object() {
                        for name in rule.as_array().unwrap() {
                            let name = name.as_str().unwrap();
                            if !object.contains_key(name) {
                                return Err(format!("{name} is required"));
                            }
                        }
                    }
                }
                "items" => {
                    for item in value.as_array().into_iter().flatten() {
                        shaped(item, rule, root)?;
                    }
                }
                keyword if VALUE_BOUNDS.contains(&keyword) => {}
                other => panic!("the walk doesn't read the keyword {other}"),
            }
        }
        Ok(())
    }

    /// each path to a field of `value`, at any depth, as the keys and indices that reach it.
    fn fields(value: &Value, at: &mut Vec<Value>, out: &mut Vec<Vec<Value>>) {
        match value {
            Value::Object(object) => {
                for (name, field) in object {
                    at.push(json!(name));
                    out.push(at.clone());
                    fields(field, at, out);
                    at.pop();
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    at.push(json!(index));
                    fields(item, at, out);
                    at.pop();
                }
            }
            _ => {}
        }
    }

    fn without(value: &Value, path: &[Value]) -> Value {
        let mut value = value.clone();
        let (last, parents) = path.split_last().unwrap();
        let parent = parents.iter().fold(&mut value, |at, step| match step {
            Value::String(name) => &mut at[name.as_str()],
            index => &mut at[index.as_u64().unwrap() as usize],
        });
        parent
            .as_object_mut()
            .unwrap()
            .remove(last.as_str().unwrap());
        value
    }

    /// what a contract writes, each document with every field serde may leave out left out, and
    /// its reader.
    struct Written {
        path: &'static str,
        documents: Vec<String>,
        read: fn(&str) -> Result<(), String>,
    }

    fn written() -> Vec<Written> {
        let record =
            crate::record::Record::from_json_line(&crate::record::tests::valid().to_string())
                .unwrap();
        let row = crate::record::tests::valid();
        // a row held near the reserve, so the walk reaches every field of its load.
        let mut loaded = crate::record::tests::valid();
        loaded["load"] = json!({
            "bytes": 1,
            "target_bytes": 2,
            "available_before_bytes": 3,
            "available_after_bytes": 2,
            "released": "end",
            "released_after_ns": null,
            "programs": [{ "name": "rustc", "resident_bytes": 1 }]
        });
        let loaded = crate::record::Record::from_json_line(&loaded.to_string()).unwrap();
        let operations: serde_json::Map<String, Value> = shikumi_sandbox::count::Operation::ALL
            .iter()
            .map(|operation| (operation.as_str().to_owned(), json!(0)))
            .collect();
        let counted: crate::counts::Counted = serde_json::from_value(json!({
            "schema_version": crate::counts::CountsVersion,
            "commit": row["commit"],
            "repetition": 0,
            "fixture": row["fixture"],
            "selection": "default",
            "scenario": row["scenario"],
            "candidate": row["candidate"],
            "built": 1,
            "operations": operations,
            "programs": {}
        }))
        .unwrap();
        let path: crate::cargo_path::CargoPath = serde_json::from_value(json!({
            "schema_version": crate::cargo_path::CargoPathVersion,
            "commit": row["commit"],
            "repetition": 0,
            "fixture": row["fixture"],
            "selection": "default",
            "scenario": row["scenario"],
            "candidate": row["candidate"],
            "round": 0,
            "wall_time_ns": 1,
            "resolution_ns": crate::cargo_path::RESOLUTION_NS,
            "jobs": 1,
            "critical_path": []
        }))
        .unwrap();
        let cores: Vec<crate::cores::Line> = [
            json!({
                "kind": "sample", "at_ns": 1, "cpus": [{ "cpu": 0, "busy_ticks": 1 }],
                "processes": [], "gone": [], "units": [], "units_gone": []
            }),
            json!({ "kind": "step", "at_ns": 1, "mark": { "edge": "start", "name": "s" } }),
            json!({
                "kind": "step", "at_ns": 2,
                "mark": {
                    "edge": "end", "name": "s",
                    "cgroup": { "state": "uncounted", "reason": { "why": "no-job-cgroup" } }
                }
            }),
            json!({
                "kind": "end", "at_ns": 3, "exit": { "code": 0, "signal": null },
                "recorder_cpu": { "user_ns": 0, "system_ns": 0 }
            }),
        ]
        .into_iter()
        .map(|line| serde_json::from_value(line).unwrap())
        .collect();
        let manifest: crate::session_files::Manifest = serde_json::from_value(json!({
            "schema_version": { "major": 1, "minor": 0 },
            "round": 0,
            "scenario": row["scenario"],
            "candidate": "built",
            "files": [{
                "slot": "aaaa",
                "session": null,
                "name": "krate/s-*/dep-graph.bin",
                "inode": 1,
                "bytes": 1,
                "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
            }]
        }))
        .unwrap();
        let trace = [
            shikumi_trace::Line::Header(shikumi_trace::Header {
                schema_version: shikumi_trace::TraceVersion,
                started_at_unix_ms: 1,
                started_at_monotonic_ns: 1,
            }),
            shikumi_trace::Line::Unit(shikumi_trace::UnitLine {
                ..shikumi_trace::UnitLine::of(
                    shikumi_contract::Text::new("u0").unwrap(),
                    shikumi_trace::Outcome::Reused,
                )
            }),
        ];
        fn each<T: serde::Serialize>(values: &[T]) -> Vec<String> {
            values
                .iter()
                .map(|value| serde_json::to_string(value).unwrap())
                .collect()
        }
        fn reads<T: serde::de::DeserializeOwned>(text: &str) -> Result<(), String> {
            serde_json::from_str::<T>(text)
                .map(drop)
                .map_err(|e| e.to_string())
        }
        vec![
            Written {
                path: "bench/schema/record.schema.json",
                documents: vec![record.to_json_line(), loaded.to_json_line()],
                read: |text| {
                    crate::record::Record::from_json_line(text)
                        .map(drop)
                        .map_err(|e| e.to_string())
                },
            },
            Written {
                path: "bench/schema/counts.schema.json",
                documents: vec![counted.to_json_line()],
                read: reads::<crate::counts::Counted>,
            },
            Written {
                path: "bench/schema/cargo-path.schema.json",
                documents: vec![path.to_json_line()],
                read: reads::<crate::cargo_path::CargoPath>,
            },
            Written {
                path: "bench/schema/cores.schema.json",
                documents: each(&cores),
                read: reads::<crate::cores::Line>,
            },
            Written {
                path: "bench/schema/session-manifest.schema.json",
                documents: vec![manifest.to_json_line()],
                read: reads::<crate::session_files::Manifest>,
            },
            Written {
                path: shikumi_trace::SCHEMA_PATH,
                documents: each(&trace),
                read: reads::<shikumi_trace::Line>,
            },
            Written {
                path: shikumi_trace::JOURNAL_SCHEMA_PATH,
                documents: each(&[
                    shikumi_trace::JournalLine::Header {
                        schema_version: shikumi_trace::JournalVersion,
                    },
                    shikumi_trace::JournalLine::Added {
                        path: "/nix/store/00000000000000000000000000000000-a".into(),
                    },
                ]),
                read: reads::<shikumi_trace::JournalLine<'static>>,
            },
            Written {
                path: shikumi_action::word::SCHEMA_PATH,
                documents: vec![
                    json!({
                        "schema": "shikumi.witness",
                        "version": { "major": 1, "minor": 0 },
                        "sandboxed": false,
                        "unlike": [{ "what": "mount", "at": "/etc/a" }],
                        "more": 0,
                        "as_found": [{ "at": "/nix/store/a", "why": "space" }]
                    })
                    .to_string(),
                ],
                read: reads::<shikumi_action::word::Word>,
            },
        ]
    }

    // a contract's tracked schema requires exactly the fields its reader requires, and its
    // writer leaves out only fields both let go: each document below, written with every field
    // serde may leave out left out, meets the schema and reads, and each of its fields, at any
    // depth, dropped in turn, is refused by the schema exactly when serde refuses it as missing.
    // the overhead units are Cargo's unit graph, which Shikumi reads and never writes.
    #[test]
    fn each_contract_s_schema_requires_what_its_reader_requires() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let contracts = written();
        let walked: std::collections::BTreeSet<&str> =
            contracts.iter().map(|contract| contract.path).collect();
        let published: std::collections::BTreeSet<&str> = super::published()
            .map(|(path, _)| path)
            .filter(|path| *path != "bench/schema/overhead-units.schema.json")
            .collect();
        assert_eq!(walked, published);
        let mut disagreements = Vec::new();
        for contract in contracts {
            let schema: Value =
                serde_json::from_str(&std::fs::read_to_string(root.join(contract.path)).unwrap())
                    .unwrap();
            for document in &contract.documents {
                let value: Value = serde_json::from_str(document).unwrap();
                if let Err(e) = shaped(&value, &schema, &schema) {
                    disagreements.push(format!("{}: {document} is refused: {e}", contract.path));
                }
                (contract.read)(document).unwrap_or_else(|e| panic!("{document}: {e}"));
                let mut paths = Vec::new();
                fields(&value, &mut Vec::new(), &mut paths);
                for path in paths {
                    let dropped = without(&value, &path);
                    let schema_takes = shaped(&dropped, &schema, &schema);
                    let read = (contract.read)(&dropped.to_string());
                    let serde_misses = read.as_ref().is_err_and(|e| e.contains("missing field"));
                    match (schema_takes, read) {
                        (Ok(()), Err(e)) if serde_misses => disagreements.push(format!(
                            "{}: without {path:?} the schema accepts and serde refuses: {e}",
                            contract.path
                        )),
                        (Err(e), Ok(())) => disagreements.push(format!(
                            "{}: without {path:?} serde reads and the schema refuses: {e}",
                            contract.path
                        )),
                        _ => {}
                    }
                }
            }
        }
        assert!(disagreements.is_empty(), "{}", disagreements.join("\n"));
    }

    // a field a definition leaves out of `required` is one a document may leave out, so its
    // schema says what the reader takes in its place, a default. the walk above drops only the
    // fields its documents hold. this one reads every definition. a definition with no `required`
    // list is a map, each of whose keys is optional.
    #[test]
    fn every_field_a_schema_lets_a_document_leave_out_has_its_default() {
        let mut unsaid = Vec::new();
        for (path, schema) in super::published() {
            if path == "bench/schema/overhead-units.schema.json" {
                continue;
            }
            let schema = serde_json::to_value(schema).unwrap();
            let defs = schema["$defs"].as_object().cloned().unwrap_or_default();
            let named = defs.iter().map(|(name, def)| (name.as_str(), def));
            for (name, def) in std::iter::once(("<top>", &schema)).chain(named) {
                let (Some(properties), Some(required)) =
                    (def["properties"].as_object(), def["required"].as_array())
                else {
                    continue;
                };
                for (field, property) in properties {
                    if !required.contains(&json!(field)) && property.get("default").is_none() {
                        unsaid.push(format!("{path}: {name}.{field}"));
                    }
                }
            }
        }
        assert!(unsaid.is_empty(), "{}", unsaid.join("\n"));
    }

    // the tracked benchmark schemas are generated from the types. this fails when one drifts, and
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
