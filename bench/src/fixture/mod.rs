pub mod checkout;
pub mod overhead;
pub mod rust_workspace;
pub mod tree;

/// the item a salt appends to a crate root: a static the program never reads, named `name`, which
/// changes the crate's output and its dependents' and nothing else about building them. `#[used]`
/// keeps it in the output however the crate is optimized, so no two salts give one output.
pub fn salt(name: &str, value: u64) -> String {
    format!("\n#[used]\nstatic {name}: u64 = {value};\n")
}
