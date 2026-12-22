//! the engine the memory-root tests build with. its runs are in a memory filesystem, going on in a
//! directory on disk once it's full.

/// an engine whose runs work in `work`, a memory filesystem, going on in `disk` once it's full.
/// its cache is in `directory`, and it's on the worktree's `sessions` where it has them. where
/// there's `machine`, a file of the test's own written as `/proc/meminfo`, it reads the machine's
/// memory from it.
pub(crate) async fn engine_in_memory(
    (store, database): (&crate::common::Store, &shikumi_state::Database),
    (work, disk, directory): (&std::path::Path, &std::path::Path, &std::path::Path),
    (sessions, machine): (Option<shikumi_engine::Sessions>, Option<&std::path::Path>),
) -> shikumi_engine::Engine<shikumi_transport::MemoryStore> {
    let (engine, fallback) = shikumi_engine::Engine::new(
        store.shared(),
        database.clone(),
        shikumi_engine::Config {
            dir: store.dir().clone(),
            work_dir: shikumi_engine::WorkPlace {
                dir: work.to_owned(),
                disk: Some(disk.to_owned()),
            },
            slots: std::num::NonZeroUsize::new(2).unwrap(),
            choice: shikumi_engine::Choice::Edit,
            // the front tier is beside the work directory on each filesystem, as a placed build's
            // is, so a build's directory moves there by a rename.
            cache: shikumi_engine::Cache {
                dir: shikumi_cache::CacheDir::new(directory.join("cache")),
                handed: shikumi_engine::WorkPlace {
                    dir: work.with_file_name("handed"),
                    disk: Some(disk.with_file_name("handed")),
                },
                locks: shikumi_state::locks::Locks::at(&directory.join("locks")),
                fetching: shikumi_engine::Fetching {
                    memory: Some(shikumi_cache::Downloads::in_memory(
                        work.with_file_name("fetches"),
                        128 << 20,
                    )),
                    ..shikumi_engine::Fetching::on_disk(directory.join("fetches"))
                },
            },
            sessions,
            machine: machine.map(shikumi_state::memory::Machine::at),
            cores: crate::config::CORES,
        },
    )
    .await
    .unwrap();
    assert_eq!(fallback, None, "the owned sandbox can't start here");
    engine
}
