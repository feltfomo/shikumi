//! the action record: what a unit runs, the same whichever executor runs it. a backend makes one
//! per unit once the unit's inputs are known. its derivation's path is its identity.
//! docs/architecture/execution.md, "Executors", says what it holds and how each executor runs it,
//! and [`builder`] holds what a daemon's Linux sandbox gives the program.

pub mod builder;
pub mod word;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;

use shikumi_contract::ClosedSet;
use shikumi_derivation::{
    Derivation, DerivationError, Labelled, OutputName, Outputs, PathError, Sha256, StoreDerivation,
    StoreDir, StoreName, StorePath,
};
use shikumi_trace::Step;

pub use shikumi_contract::Family;

/// what turns a stable rustc's unstable features on. it may reach the cargo that plans a Rust
/// build, never a unit: a unit built with it on could use what a stable build refuses.
pub const BOOTSTRAP: &str = "RUSTC_BOOTSTRAP";

/// the name of an action's one output.
pub const OUTPUT: &str = "out";

/// what a named input's entry in the store directory starts with: a name no store path has, since
/// a store path's starts with its hash.
const NAMED: &str = ".shikumi-";

/// the entry in the store directory a program sees the input named `name` at.
pub fn named_entry(name: &str) -> String {
    format!("{NAMED}{name}")
}

/// `name` as a named input's name. a program sees the input at [`named_path`], so the name is
/// one a store path could carry, never a path of its own.
pub fn input_name(name: &str) -> Result<StoreName, ActionError> {
    StoreName::new(name).map_err(|error| ActionError::Named(name.to_owned(), error))
}

/// the path a program sees the input named `name` at.
pub fn named_path(dir: &StoreDir, name: &str) -> String {
    format!("{}/{}", dir.as_str(), named_entry(name))
}

/// [`OUTPUT`] as a derivation's output name.
pub fn output() -> &'static OutputName {
    static OUTPUT_NAME: LazyLock<OutputName> =
        LazyLock::new(|| OutputName::new(OUTPUT).expect("`out` is an output name"));
    &OUTPUT_NAME
}

/// what an action's program writes at its output path. a daemon's builder starts with nothing
/// there and makes either. the owned sandbox makes a directory output itself, empty, before the
/// program starts. it doesn't run an action with a file output, which builds as a derivation.
/// the action's derivation doesn't record which, since a daemon doesn't need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Writes {
    Directory,
    File,
}

shikumi_contract::closed_set! {
    /// what an action's program does, which decides the step a trace times it as.
    Work {
        Compile = "compile",
        Link = "link",
        Unpack = "unpack",
    }
}

impl Work {
    pub fn step(self) -> Step {
        match self {
            Self::Compile => Step::Compile,
            Self::Link => Step::Link,
            Self::Unpack => Step::Unpack,
        }
    }

    /// the work whose program a span of `step` times: what a trace's reader knows a unit did by.
    pub fn of_step(step: Step) -> Option<Self> {
        Self::find_by(Self::step, step)
    }
}

/// a part of an argument or an environment value: text, or the path the output is written to,
/// which each executor fills in, since neither knows it until it runs the action.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Piece {
    Text(String),
    Output,
}

/// an argument or environment value, as pieces.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Template(Vec<Piece>);

impl Template {
    pub fn new(pieces: Vec<Piece>) -> Self {
        Self(pieces)
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self(vec![Piece::Text(text.into())])
    }

    /// the output's path on its own.
    pub fn output() -> Self {
        Self(vec![Piece::Output])
    }

    /// the value with `output` where the output's path goes.
    pub fn render(&self, output: &str) -> String {
        let mut rendered = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(text) => rendered.push_str(text),
                Piece::Output => rendered.push_str(output),
            }
        }
        rendered
    }
}

impl From<&str> for Template {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

/// a program inside a store path, such as `bin/rustc` in a toolchain.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Program {
    pub package: StorePath,
    /// the program's path inside the package, without a leading `/`.
    pub path: String,
}

impl Program {
    pub fn absolute(&self, dir: &StoreDir) -> String {
        format!("{}/{}", dir.display(&self.package), self.path)
    }

    /// the name the program sees as its own: the file name of its path, as a daemon passes it.
    pub fn arg0(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// a derivation for `system` that starts with the program of `witness`, Shikumi's own, which says
/// what the build could see and then becomes `program`. what the caller gives the derivation as
/// arguments after this are `program`'s, and it's shown each path of `sorted` as its sorted copy.
/// docs/architecture/provenance.md, "What a build says of itself", says why every derivation starts
/// so.
pub fn witnessed(
    dir: &StoreDir,
    witness: &StorePath,
    name: StoreName,
    outputs: Outputs,
    system: &str,
    sorted: &BTreeSet<StorePath>,
    program: &str,
) -> Derivation {
    let builder = format!("{}/{}", dir.display(witness), shikumi_witness::PROGRAM);
    let mut drv = Derivation::new(name, outputs, system, builder);
    for source in sorted {
        drv.arg(shikumi_witness::SORTED);
        drv.arg(dir.display(source));
    }
    drv.arg(program);
    drv.input_source(witness.clone());
    drv
}

/// the program a derivation runs for its unit, and that program's arguments. it's what
/// [`witnessed`] was given, or the derivation's own builder where it starts with nothing else.
pub fn unit_program(drv: &StoreDerivation) -> (&str, &[String]) {
    let witnessed = drv
        .builder()
        .ends_with(&format!("/{}", shikumi_witness::PROGRAM));
    let mut args = drv.args();
    while let [word, _, rest @ ..] = args
        && witnessed
        && word == shikumi_witness::SORTED
    {
        args = rest;
    }
    match args {
        [program, args @ ..] if witnessed => (program, args),
        args => (drv.builder(), args),
    }
}

/// one unit's action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    name: StoreName,
    family: Family,
    work: Work,
    system: String,
    program: Program,
    args: Vec<Template>,
    env: BTreeMap<String, Template>,
    inputs: BTreeSet<StorePath>,
    /// inputs the program sees at [`named_path`], by name.
    named: BTreeMap<String, StorePath>,
    /// inputs the program sees as their sorted copies.
    sorted: BTreeSet<StorePath>,
    writes: Writes,
    /// what the action's derivation starts with. the owned sandbox runs none, so it's no input.
    witness: StorePath,
}

impl Action {
    /// an action running `program`, whose package is a declared input from the start, doing
    /// `work`, and which `writes` its output, named `name`, the unit's. its derivation starts with
    /// the program of `witness`, as [`witnessed`] says.
    pub fn new(
        name: StoreName,
        family: Family,
        work: Work,
        writes: Writes,
        system: impl Into<String>,
        program: Program,
        witness: StorePath,
    ) -> Self {
        Self {
            inputs: BTreeSet::from([program.package.clone()]),
            name,
            family,
            work,
            writes,
            system: system.into(),
            program,
            args: Vec::new(),
            env: BTreeMap::new(),
            named: BTreeMap::new(),
            sorted: BTreeSet::new(),
            witness,
        }
    }

    pub fn arg(mut self, arg: impl Into<Template>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// sets an environment variable. a variable the daemon sets for every builder, or that
    /// Shikumi sets for every action, is refused, since an executor couldn't honour it the same
    /// way the other does.
    pub fn env(
        mut self,
        name: impl Into<String>,
        value: impl Into<Template>,
    ) -> Result<Self, ActionError> {
        let name = name.into();
        if builder::reserved(&name) {
            return Err(ActionError::Reserved(name));
        }
        if name == BOOTSTRAP {
            return Err(ActionError::Bootstrap);
        }
        self.env.insert(name, value.into());
        Ok(self)
    }

    /// whether [`Action::env`] takes a variable named `name`.
    pub fn can_set(name: &str) -> bool {
        !builder::reserved(name) && name != BOOTSTRAP
    }

    /// declares an input: a store path the program may read, with everything it refers to.
    pub fn input(mut self, path: StorePath) -> Self {
        self.inputs.insert(path);
        self
    }

    /// declares an input the program also sees at [`named_path`] for `name`, which
    /// [`input_name`] has to accept. that path says what the input is, not which bytes, so a tool
    /// that hashes where it read an input from sees the same path after the input is rebuilt. the
    /// owned sandbox binds the input there. under a derivation the program links it there itself,
    /// as its backend tells it to. docs/architecture/rust-backend.md, "Named libraries", says why.
    pub fn named(mut self, name: &str, path: StorePath) -> Result<Self, ActionError> {
        input_name(name)?;
        self.inputs.insert(path.clone());
        self.named.insert(name.to_owned(), path);
        Ok(self)
    }

    /// declares an input, a directory, that the program may list, so either executor shows it as
    /// its sorted copy at its own store path.
    pub fn sorted(mut self, path: StorePath) -> Self {
        self.inputs.insert(path.clone());
        self.sorted.insert(path);
        self
    }

    /// the inputs the program sees as their sorted copies.
    pub fn sorted_inputs(&self) -> &BTreeSet<StorePath> {
        &self.sorted
    }

    /// the inputs the program sees at a path of their name's, by name.
    pub fn named_inputs(&self) -> &BTreeMap<String, StorePath> {
        &self.named
    }

    pub fn name(&self) -> &StoreName {
        &self.name
    }

    pub fn family(&self) -> &Family {
        &self.family
    }

    pub fn writes(&self) -> Writes {
        self.writes
    }

    pub fn work(&self) -> Work {
        self.work
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn inputs(&self) -> &BTreeSet<StorePath> {
        &self.inputs
    }

    /// the arguments, with `output` as the output's path.
    pub fn args(&self, output: &str) -> Vec<String> {
        self.args.iter().map(|arg| arg.render(output)).collect()
    }

    /// the action's derivation, which starts with the witness and runs the action's program, with
    /// the inputs as input sources and `out` as its one output. the output's path appears in
    /// arguments and the environment as its placeholder, which the daemon replaces as the build
    /// starts. the family is in the environment too, so two actions in different families never
    /// share a derivation. the output is never substituted, since a unit's output is found through
    /// Shikumi's action index.
    pub fn derivation(&self, dir: &StoreDir) -> Result<StoreDerivation, ActionError> {
        let placeholder = output().placeholder();
        let mut drv = witnessed(
            dir,
            &self.witness,
            self.name.clone(),
            Outputs::InputAddressed(BTreeSet::from([output().clone()])),
            &self.system,
            &self.sorted,
            &self.program.absolute(dir),
        );
        for arg in &self.args {
            drv.arg(arg.render(&placeholder));
        }
        for (name, value) in self.derivation_env(&placeholder) {
            drv.env(name, value);
        }
        for input in &self.inputs {
            drv.input_source(input.clone());
        }
        Ok(dir.synthesize(drv)?)
    }

    /// the variables the action's derivation sets, with `output` as the output's path. a daemon
    /// adds `out` itself.
    fn derivation_env(&self, output: &str) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = self
            .env
            .iter()
            .map(|(name, value)| (name.clone(), value.render(output)))
            .collect();
        env.insert(builder::FAMILY.to_owned(), self.family.as_str().to_owned());
        env.insert(builder::ALLOW_SUBSTITUTES.to_owned(), String::new());
        env
    }

    /// the action's identity with `exposed`, one of its inputs, stood in for by a fixed name,
    /// wherever it's an input or its path is written. two actions that differ only in which store
    /// path they're given there have one key.
    pub fn key_standing_in(&self, dir: &StoreDir, exposed: &StorePath) -> Sha256 {
        // every field by name, so one added to an action fails to build here until it's keyed.
        let Self {
            name,
            family,
            work,
            system,
            program,
            args,
            env,
            inputs,
            named,
            sorted,
            writes,
            witness,
        } = self;
        let path = dir.display(exposed);
        let stand_in = |text: &str| text.replace(&path, "<exposed>");
        let mut key = Labelled::default();
        key.field("name", name.as_str());
        key.field("family", family.as_str());
        key.field("work", work.as_str());
        key.field(
            "writes",
            match writes {
                Writes::Directory => "directory",
                Writes::File => "file",
            },
        );
        key.field("system", system);
        key.field("witness", &dir.display(witness));
        key.field("program", &stand_in(&program.absolute(dir)));
        for arg in args {
            key.field("arg", &stand_in(&arg.render("/out")));
        }
        for (variable, value) in env {
            key.field("env", variable);
            key.field("value", &stand_in(&value.render("/out")));
        }
        for input in inputs.iter().filter(|input| *input != exposed) {
            key.field("input", &dir.display(input));
        }
        for (name, input) in named {
            key.field("named", name);
            key.field("as", &stand_in(&dir.display(input)));
        }
        for input in sorted {
            key.field("sorted", &stand_in(&dir.display(input)));
        }
        key.finish()
    }

    /// the environment the program runs with, as a daemon's Linux sandbox builds it for the
    /// action's derivation: `output` is the derivation's real output path, and `cores` what
    /// `NIX_BUILD_CORES` says.
    pub fn environment(
        &self,
        dir: &StoreDir,
        output: &str,
        cores: u32,
    ) -> BTreeMap<String, String> {
        let mut env = self.derivation_env(output);
        env.insert(OUTPUT.to_owned(), output.to_owned());
        builder::environment(dir, env, cores)
    }
}

#[derive(Debug)]
pub enum ActionError {
    /// a variable an executor sets itself.
    Reserved(String),
    /// [`BOOTSTRAP`], which no unit is given.
    Bootstrap,
    /// a named input's name that isn't a store name, and why.
    Named(String, PathError),
    Derivation(DerivationError),
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reserved(name) => write!(
                f,
                "an action can't set {name}: every builder gets it from its executor"
            ),
            Self::Bootstrap => write!(
                f,
                "an action can't set {BOOTSTRAP}: no unit built through Shikumi uses unstable features"
            ),
            Self::Named(name, error) => write!(
                f,
                "an input can't be named {name:?}, which isn't a store name: {error}"
            ),
            Self::Derivation(error) => write!(f, "the action's derivation: {error}"),
        }
    }
}

impl std::error::Error for ActionError {}

impl From<DerivationError> for ActionError {
    fn from(error: DerivationError) -> Self {
        Self::Derivation(error)
    }
}

#[cfg(test)]
mod tests {

    // the key stands for every field but the one input stood in for: changing that input, which
    // the action's arguments name, leaves it, and changing anything else moves it.
    #[test]
    fn an_action_s_key_holds_across_its_exposed_input_and_nothing_else() {
        let dir = StoreDir::default();
        let path = |hash: char, name: &str| {
            StorePath::from_base_name(&format!("{}-{name}", hash.to_string().repeat(32))).unwrap()
        };
        let program = Program {
            package: path('0', "tool"),
            path: "bin/tool".to_owned(),
        };
        let action = |source: &StorePath, extra: &str| {
            Action::new(
                StoreName::new("unit").unwrap(),
                Family::new("test").unwrap(),
                Work::Compile,
                Writes::File,
                "x86_64-linux",
                program.clone(),
                program.package.clone(),
            )
            .arg(Template::text(format!(
                "{}/src/lib.rs",
                dir.display(source)
            )))
            .arg(extra)
            .env("MANIFEST", Template::text(dir.display(source)))
            .unwrap()
            .input(source.clone())
        };
        let (one, two) = (path('1', "source"), path('2', "source"));
        let key = |action: &Action, exposed: &StorePath| action.key_standing_in(&dir, exposed);
        assert_eq!(key(&action(&one, "a"), &one), key(&action(&two, "a"), &two));
        assert_ne!(key(&action(&one, "a"), &one), key(&action(&one, "b"), &one));
        assert_ne!(
            key(&action(&one, "a").input(path('3', "dep")), &one),
            key(&action(&one, "a"), &one)
        );
    }

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn action(family: &str) -> Action {
        Action::new(
            StoreName::new("unit").unwrap(),
            Family::new(family).unwrap(),
            Work::Compile,
            Writes::File,
            "x86_64-linux",
            Program {
                package: path("busybox"),
                path: "bin/busybox".to_owned(),
            },
            path("busybox"),
        )
        .arg("touch")
        .arg(Template::output())
    }

    // the derivation names the output through its placeholder, which every implementation
    // replaces, and the program's environment names it by the path the derivation gives it: the
    // same path the daemon puts in place of the placeholder.
    #[test]
    fn the_output_is_the_placeholder_in_the_derivation_and_its_path_in_the_environment() {
        let dir = StoreDir::default();
        let drv = action("opt0").derivation(&dir).unwrap();
        let placeholder = output().placeholder();
        let program = format!("{}/bin/busybox", dir.display(&path("busybox")));
        let args = ["touch".to_owned(), placeholder];
        assert_eq!(unit_program(&drv), (program.as_str(), &args[..]));
        let out = dir.display(drv.output(OUTPUT).unwrap());
        let env = action("opt0").environment(&dir, &out, 1);
        assert_eq!(env[OUTPUT], out);
        assert_eq!(drv.env()[OUTPUT], out);
        // it starts with the witness, whose package this action's is.
        assert_eq!(
            drv.builder(),
            format!(
                "{}/{}",
                dir.display(&path("busybox")),
                shikumi_witness::PROGRAM
            )
        );
        assert!(drv.input_sources().contains(&path("busybox")));
    }

    // the action index keys on the derivation, so an action in another family has to be another
    // derivation even when its program and arguments are the same.
    #[test]
    fn actions_in_two_families_are_two_derivations() {
        let dir = StoreDir::default();
        let opt0 = action("opt0").derivation(&dir).unwrap();
        let incremental = action("opt0-incremental").derivation(&dir).unwrap();
        assert_ne!(opt0.path(), incremental.path());
    }

    // a stable rustc with RUSTC_BOOTSTRAP set accepts unstable features, so a unit given it could
    // build what a stable build refuses. no action, whoever makes it, can carry it.
    #[test]
    fn an_action_refuses_rustc_bootstrap() {
        assert!(matches!(
            action("opt0").env(BOOTSTRAP, "1"),
            Err(ActionError::Bootstrap)
        ));
    }
}
