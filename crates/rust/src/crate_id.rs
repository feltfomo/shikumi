//! the id rustc gives a crate, and the `-C metadata` value Shikumi picks for a library so that
//! id falls on the side of the range its kind of package belongs on.
//!
//! why the lowest id matters, and how a test holds the id to each toolchain the flake builds with,
//! is docs/architecture/rust-backend.md, "Crate ids".

use shikumi_derivation::Sha256;

/// rustc's id for a crate named `name` (`StableCrateId::new`, `rustc_span/src/def_id.rs`, the same
/// at 1.99.0 and 1.100.0), an executable or not, given `metadata`, its `-C metadata`
/// values, by the rustc whose version string is `version`: the hashed string is what
/// `rustc --version` prints after `rustc `, the toolchain's `CFG_VERSION`
/// (`rustc_version_str`, `rustc_interface/src/util.rs`, at 1.99.0 and 1.100.0), never the
/// release number alone.
///
/// written here rather than taken from a crate: it's a dozen lines of SipHash that have to match
/// rustc bit for bit, which its tests pin.
pub(crate) fn crate_id(name: &str, exe: bool, metadata: &[&str], version: &str) -> u64 {
    let mut metadata = metadata.to_vec();
    metadata.sort_unstable();
    metadata.dedup();
    let mut stream = Vec::with_capacity(name.len() + version.len() + 32);
    // a `str` goes into rustc's stable hasher, rustc-stable-hash 0.1.2's at 1.99.0 and 1.100.0, as
    // its bytes and one 0xff (`Hasher::write_str`'s default, `library/core/src/hash/mod.rs`), a
    // `usize` as eight bytes little-endian.
    stream.extend_from_slice(name.as_bytes());
    stream.push(0xff);
    stream.extend_from_slice(b"metadata");
    for value in metadata {
        stream.extend_from_slice(&(value.len() as u64).to_le_bytes());
        stream.extend_from_slice(value.as_bytes());
    }
    stream.extend_from_slice(if exe { b"exe" } else { b"lib" });
    stream.extend_from_slice(version.as_bytes());
    sip13_128_first(0, 0, &stream)
}

/// which half of the id range a library's id falls in: a package an edit can change, a path
/// package, is in the upper half, every other below all of them.
pub(crate) fn upper(id: u64) -> bool {
    id >> 63 == 1
}

/// the `-C metadata` value for a library named `name` whose identity hashes to `text`, the first
/// that puts its id in the half `edited` says: the digest of `text` and a count, tried from none.
/// half the counts land in either half, so one or two digests settle it.
pub(crate) fn metadata(text: &str, name: &str, edited: bool, version: &str) -> Sha256 {
    let mut tried = Sha256::digest(text.as_bytes());
    let mut count = 0u64;
    loop {
        let hex = tried.to_hex();
        if upper(crate_id(name, false, &[&hex[..METADATA_LEN]], version)) == edited {
            return tried;
        }
        count += 1;
        tried = Sha256::digest(format!("{text}\n{count}").as_bytes());
    }
}

/// how much of a unit's hash it gives rustc as `-C metadata`.
pub(crate) const METADATA_LEN: usize = 16;

/// the first 64-bit word of SipHash-1-3 with a 128-bit output keyed by `k0` and `k1`, as rustc's
/// `SipHasher128` gives it (`rustc_stable_hash` 0.1.2, `sip128.rs`, the version rustc 1.99.0 and
/// 1.100.0 lock): the 128-bit variant starts with 0xee in `v1`, and the first word of its output is
/// `v0 ^ v1 ^ v2 ^ v3` after the first three finishing rounds.
fn sip13_128_first(k0: u64, k1: u64, bytes: &[u8]) -> u64 {
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d ^ 0xee,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    let (words, tail) = bytes.as_chunks::<8>();
    for word in words {
        let m = u64::from_le_bytes(*word);
        v[3] ^= m;
        round(&mut v);
        v[0] ^= m;
    }
    let mut last = [0u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    last[7] = bytes.len() as u8;
    let m = u64::from_le_bytes(last);
    v[3] ^= m;
    round(&mut v);
    v[0] ^= m;
    v[2] ^= 0xee;
    for _ in 0..3 {
        round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

fn round(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[2] = v[2].wrapping_add(v[3]);
    v[1] = v[1].rotate_left(13) ^ v[0];
    v[3] = v[3].rotate_left(16) ^ v[2];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[1]);
    v[0] = v[0].wrapping_add(v[3]);
    v[1] = v[1].rotate_left(17) ^ v[2];
    v[3] = v[3].rotate_left(21) ^ v[0];
    v[2] = v[2].rotate_left(32);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// each toolchain the flake builds with: the version string its rustc hashes, and the ids it
    /// gave three crates, read back from the disambiguators in their v0 symbols. its `-C metadata`
    /// values sorted and deduplicated, with none, and for an executable. a new toolchain adds its
    /// row, or `rustc_takes_a_shared_instance_from_the_crate_shikumi_puts_lowest` refuses it.
    const PINNED: [(&str, [u64; 3]); 2] = [
        (
            "1.99.0 (b940084d7 2026-09-28) (built from a source tarball)",
            [
                0x4cc0_c043_df3d_bbfb,
                0x07a8_69ab_7999_c1d0,
                0x1aa0_d2e9_be34_c143,
            ],
        ),
        (
            "1.100.0 (0ef1bc386 2026-11-09)",
            [
                0x025e_d567_49df_6284,
                0x0e06_1110_7f81_e5d6,
                0x8ce4_bb92_ae18_54e0,
            ],
        ),
    ];

    /// a version string for the tests that only need one.
    const VERSION: &str = PINNED[0].0;

    // the reference vectors rustc's hasher is tested with (`sip128/tests.rs` in
    // rustc-stable-hash 0.1.2): keys 0..15, the input bytes 0..n, the output's first word.
    #[test]
    fn the_hash_is_rustc_s_siphash() {
        let (k0, k1) = (0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908);
        let input: Vec<u8> = (0..64).collect();
        for (length, first) in [
            (0, 0xbea5_8827_b2bc_7ee7),
            (1, 0xa8ed_d360_0437_6ffc),
            (12, 0xa819_489e_8592_3fe5),
            (35, 0xea07_193f_c0c9_6351),
        ] {
            assert_eq!(sip13_128_first(k0, k1, &input[..length]), first, "{length}");
        }
    }

    #[test]
    fn an_id_is_the_one_rustc_gives() {
        for (version, [none, sorted, exe]) in PINNED {
            assert_eq!(crate_id("alpha", false, &[], version), none, "{version}");
            assert_eq!(
                crate_id("alpha", false, &["zz", "abc", "zz"], version),
                sorted,
                "{version}"
            );
            assert_eq!(crate_id("eps", true, &["x"], version), exe, "{version}");
        }
    }

    /// the flake's rustc, and the version string it hashes, read as a plan reads it.
    fn rustc() -> (String, String) {
        let root = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let dir = shikumi_derivation::StoreDir::default();
        let toolchain = crate::Toolchain::from_links(std::path::Path::new(&root), &dir).unwrap();
        let rustc = toolchain.rustc_program(&dir);
        let printed = std::process::Command::new(&rustc)
            .arg("-vV")
            .env_remove(crate::VERSION_OVERRIDE)
            .output()
            .unwrap();
        let host = crate::Host {
            triple: String::new(),
            version: String::from_utf8(printed.stdout).unwrap(),
            cfg: Vec::new(),
            rustflags: Vec::new(),
        };
        let version = host.crate_id_version().unwrap().to_owned();
        (rustc, version)
    }

    /// compiles `name`'s `code` as an rlib in `dir` with `metadata`, reading the crates `deps`
    /// there, and returns what rustc wrote as assembly.
    fn compile(
        rustc: &str,
        dir: &std::path::Path,
        (name, code, metadata): (&str, &str, &str),
        deps: &[&str],
    ) -> String {
        let source = dir.join(format!("{name}.rs"));
        std::fs::write(&source, code).unwrap();
        let mut command = std::process::Command::new(rustc);
        command
            .args([
                "--edition=2024",
                "--crate-type=rlib",
                "-Copt-level=0",
                "--crate-name",
                name,
            ])
            .arg(format!("-Cmetadata={metadata}"))
            .arg("-Csymbol-mangling-version=v0")
            .arg("--emit=link,asm")
            .arg("--out-dir")
            .arg(dir)
            .arg("-L")
            .arg(dir)
            .env_remove("RUSTC_FORCE_RUSTC_VERSION");
        for dep in deps {
            command.arg("--extern").arg(format!(
                "{dep}={}",
                dir.join(format!("lib{dep}.rlib")).display()
            ));
        }
        let built = command.arg(&source).output().unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        std::fs::read_to_string(dir.join(format!("{name}.s"))).unwrap()
    }

    /// the crate `name` with the id `id` as a v0 symbol's crate root: `C`, then `s` and the id
    /// less one as a base-62 number, which is `_` alone for none and otherwise the number less
    /// one in digits before the `_`, then the name with its length
    /// (`rustc_symbol_mangling/src/v0.rs`, `push_disambiguator` and `push_integer_62`, the same at
    /// 1.99.0 and 1.100.0).
    fn v0_root(id: u64, name: &str) -> String {
        const DIGITS: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let mut digits = Vec::new();
        if let Some(mut rest) = id.checked_sub(2) {
            loop {
                digits.push(DIGITS[(rest % 62) as usize]);
                rest /= 62;
                if rest == 0 {
                    break;
                }
            }
        }
        digits.reverse();
        let digits = String::from_utf8(digits).unwrap();
        format!("Cs{digits}_{}{name}", name.len())
    }

    // two crates export one generic instance and a third uses it. every id rustc used, read from
    // the symbols it wrote, is the one this module computes, under the toolchain the test runs
    // with, so a toolchain or formula that differs fails here. rustc then links the instance from
    // the crate whose metadata was picked for a registry package, whichever of the two that is.
    #[test]
    fn rustc_takes_a_shared_instance_from_the_crate_shikumi_puts_lowest() {
        let (rustc, version) = rustc();
        assert!(
            PINNED.iter().any(|(pinned, _)| *pinned == version),
            "the toolchain's rustc hashes {version:?}, which `PINNED` has no ids for: read them \
             from its symbols and add its row"
        );
        for registry in ["reg", "path"] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            let picked = |name: &str| {
                let hex = metadata(name, name, name != registry, &version).to_hex();
                hex[..METADATA_LEN].to_owned()
            };
            let alpha = "pub fn shared<T: Default>() -> T { T::default() }\n";
            compile(&rustc, dir, ("alpha", alpha, "alpha"), &[]);
            let exporter =
                |name: &str| format!("pub fn {name}() -> u64 {{ alpha::shared::<u64>() }}\n");
            for name in ["reg", "path"] {
                compile(
                    &rustc,
                    dir,
                    (name, &exporter(name), &picked(name)),
                    &["alpha"],
                );
            }
            let user =
                "pub fn user() -> u64 { alpha::shared::<u64>() + reg::reg() + path::path() }\n";
            let assembly = compile(
                &rustc,
                dir,
                ("user", user, "user"),
                &["alpha", "reg", "path"],
            );
            for (name, metadata) in [
                ("alpha", "alpha".to_owned()),
                ("reg", picked("reg")),
                ("path", picked("path")),
                ("user", "user".to_owned()),
            ] {
                // every crate root of `name` ends in `_<length><name>`, so they all carry the
                // computed id only when the two counts agree.
                let computed = crate_id(name, false, &[&metadata], &version);
                let rooted = assembly.matches(&v0_root(computed, name)).count();
                let roots = assembly.matches(&format!("_{}{name}", name.len())).count();
                assert!(
                    rooted > 0 && rooted == roots,
                    "rustc gave {name} another id than {computed:#x}: {rooted} of {roots} roots"
                );
            }
            let supplied: Vec<&str> = assembly
                .lines()
                .filter(|line| line.contains("5alpha6shared"))
                .collect();
            let by = |name: &str| format!("_{}{name}", name.len());
            assert!(
                !supplied.is_empty() && supplied.iter().all(|line| line.contains(&by(registry))),
                "rustc took the instance from another crate than {registry}: {supplied:?}"
            );
        }
    }

    // the value picked for a library puts its id in the half asked for, whichever that is.
    #[test]
    fn a_library_s_metadata_puts_its_id_on_its_side() {
        for (at, name) in ["alpha", "beta", "gamma", "delta"].into_iter().enumerate() {
            for edited in [false, true] {
                let text = format!("{name}\n{at}");
                let picked = metadata(&text, name, edited, VERSION).to_hex();
                let id = crate_id(name, false, &[&picked[..METADATA_LEN]], VERSION);
                assert_eq!(upper(id), edited, "{name}");
            }
        }
    }
}
