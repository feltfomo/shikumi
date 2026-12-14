//! a capture's user-space addresses named by symbol: each placed in the file its process had
//! mapped there when the sample was taken, as the capture's mapping records say, and named from
//! that file's symbol table, without its debug information.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::sync::OnceLock;

use object::read::{Object as _, ObjectSegment as _, SymbolMap, SymbolMapEntry};

use crate::perf_data::Mapping;

/// the mapped files of a capture and their symbol tables, each read the first time an address
/// falls in it, so a system-wide capture's thousands of files cost only the few its kept samples
/// ran in.
#[derive(Debug)]
pub struct UserSymbols {
    /// each process's mappings, by start.
    regions: HashMap<i64, Regions>,
    tables: HashMap<String, OnceLock<Result<Table, String>>>,
}

#[derive(Debug, Default)]
struct Regions {
    by_start: Vec<Mapping>,
    /// the longest of them, which bounds how far back from an address a region holding it starts.
    longest: u64,
}

/// one file's load segments and symbols.
#[derive(Debug)]
struct Table {
    /// the file's inode as it was read, which a mapping of the file at this path names too. the
    /// device isn't compared: the kernel's device for a file needn't be the one `stat` gives it,
    /// as on btrfs, where `stat` gives the subvolume's.
    ino: u64,
    /// each load segment's file offset, its length in the file, and its address.
    segments: Vec<(u64, u64, u64)>,
    symbols: SymbolMap<Named>,
}

#[derive(Debug)]
struct Named {
    address: u64,
    size: u64,
    name: String,
}

impl SymbolMapEntry for Named {
    fn address(&self) -> u64 {
        self.address
    }

    fn size(&self) -> u64 {
        self.size
    }
}

impl UserSymbols {
    pub fn of(mappings: &[Mapping]) -> Self {
        let mut regions: HashMap<i64, Regions> = HashMap::new();
        let mut tables = HashMap::new();
        for mapping in mappings {
            let regions = regions.entry(mapping.pid).or_default();
            regions.longest = regions.longest.max(mapping.len);
            regions.by_start.push(mapping.clone());
            tables
                .entry(mapping.file.clone())
                .or_insert_with(OnceLock::new);
        }
        for regions in regions.values_mut() {
            regions.by_start.sort_by_key(|m| (m.start, m.at_ns));
        }
        Self { regions, tables }
    }

    /// `ip` in process `pid` at `at_ns`, by its symbol, demangled; or why it has none.
    pub fn name(&self, pid: i64, at_ns: u64, ip: u64) -> String {
        let Some(mapping) = self.mapping(pid, at_ns, ip) else {
            return "[no mapping holds it]".to_owned();
        };
        let table = self.tables[&mapping.file].get_or_init(|| Table::read(&mapping.file));
        let table = match table {
            Ok(table) => table,
            Err(why) => return format!("[{why}]"),
        };
        if mapping.id.is_some_and(|id| id.ino != table.ino) {
            return format!("[{} isn't the file the capture mapped]", mapping.file);
        }
        let offset = ip - mapping.start + mapping.pgoff;
        let named = table
            .segments
            .iter()
            .find(|(from, len, _)| (*from..from + len).contains(&offset))
            .and_then(|(from, _, address)| table.symbols.containing(offset - from + address));
        match named {
            Some(named) => format!("{:#}", rustc_demangle::demangle(&named.name)),
            None => format!("[unnamed in {}]", mapping.file),
        }
    }

    /// the region of `pid` that held `ip` at `at_ns`: of those covering it, the one mapped last
    /// by then.
    fn mapping(&self, pid: i64, at_ns: u64, ip: u64) -> Option<&Mapping> {
        let regions = self.regions.get(&pid)?;
        let after = regions.by_start.partition_point(|m| m.start <= ip);
        regions.by_start[..after]
            .iter()
            .rev()
            .take_while(|m| ip - m.start < regions.longest)
            .filter(|m| ip - m.start < m.len && m.at_ns <= at_ns)
            .max_by_key(|m| m.at_ns)
    }
}

impl Table {
    fn read(path: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("reading {path}: {e}"))?;
        let metadata = std::fs::metadata(path).map_err(|e| format!("reading {path}: {e}"))?;
        let file = object::File::parse(&*bytes).map_err(|e| format!("parsing {path}: {e}"))?;
        let segments = file
            .segments()
            .map(|segment| {
                let (from, len) = segment.file_range();
                (from, len, segment.address())
            })
            .collect();
        // names are kept as the file has them and demangled when one is looked up: a binary's
        // symbols run to hundreds of thousands, and a capture names a few hundred of them.
        let symbols = SymbolMap::new(
            file.symbol_map()
                .symbols()
                .iter()
                .map(|symbol| Named {
                    address: symbol.address(),
                    size: symbol.size(),
                    name: symbol.name().to_owned(),
                })
                .collect(),
        );
        Ok(Self {
            ino: metadata.ino(),
            segments,
            symbols,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::perf_data::FileId;

    /// a function of this test binary whose address a planted user chain names.
    #[inline(never)]
    pub(crate) fn marker() -> u64 {
        std::hint::black_box(7)
    }

    /// the region of this process that holds `marker`, as its own `/proc/self/maps` line says,
    /// the way an MMAP2 record of it reads: the device and inode as the kernel's mapping names
    /// them, the device not necessarily the one `stat` gives the file, as on btrfs, where `stat`
    /// gives a subvolume's.
    pub(crate) fn marker_mapping(pid: i64) -> Mapping {
        let address = marker as fn() -> u64 as usize as u64;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let line = maps
            .lines()
            .find(|line| {
                let range = line.split_whitespace().next().unwrap();
                let (from, to) = range.split_once('-').unwrap();
                (u64::from_str_radix(from, 16).unwrap()..u64::from_str_radix(to, 16).unwrap())
                    .contains(&address)
            })
            .unwrap();
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (from, to) = fields[0].split_once('-').unwrap();
        let start = u64::from_str_radix(from, 16).unwrap();
        let (major, minor) = fields[3].split_once(':').unwrap();
        Mapping {
            pid,
            at_ns: 1,
            start,
            len: u64::from_str_radix(to, 16).unwrap() - start,
            pgoff: u64::from_str_radix(fields[2], 16).unwrap(),
            file: fields[5].to_owned(),
            id: Some(FileId {
                dev: (
                    u32::from_str_radix(major, 16).unwrap(),
                    u32::from_str_radix(minor, 16).unwrap(),
                ),
                ino: fields[4].parse().unwrap(),
            }),
        }
    }

    // an address inside a function of a mapped file is named by that function, demangled, from
    // the file's own symbol table, whatever device the mapping names, since the kernel's device
    // for a file needn't be the one `stat` gives it; a mapping whose inode isn't the file's at its
    // path, and an address no mapping of its process holds, say so rather than name something else.
    #[test]
    fn a_user_address_is_named_by_the_function_of_the_file_mapped_there() {
        let address = marker as fn() -> u64 as usize as u64;
        let mapping = marker_mapping(5);
        let symbols = UserSymbols::of(std::slice::from_ref(&mapping));
        assert_eq!(
            symbols.name(5, 10, address + 1),
            "shikumi_bench::user_symbols::tests::marker"
        );
        let other_device = Mapping {
            id: mapping.id.map(|id| FileId {
                dev: (0xfff, 0xfffff),
                ..id
            }),
            ..mapping.clone()
        };
        assert_eq!(
            UserSymbols::of(&[other_device]).name(5, 10, address + 1),
            "shikumi_bench::user_symbols::tests::marker"
        );
        assert_eq!(symbols.name(6, 10, address + 1), "[no mapping holds it]");
        assert_eq!(symbols.name(5, 0, address + 1), "[no mapping holds it]");
        let moved = Mapping {
            id: mapping.id.map(|id| FileId {
                ino: id.ino + 1,
                ..id
            }),
            ..mapping.clone()
        };
        let symbols = UserSymbols::of(&[moved]);
        assert_eq!(
            symbols.name(5, 10, address + 1),
            format!("[{} isn't the file the capture mapped]", mapping.file)
        );
    }
}
