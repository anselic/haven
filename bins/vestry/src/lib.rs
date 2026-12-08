//! The parts of `vestry` other tools share: reading a `vestry.toml` manifest
//! and locating a project's files ([`config`]), and fetching git dependencies
//! ([`git`]), and finding the toolchain's prebuilt libraries ([`sysroot`]). The `vestry` binary builds on these; the language server reads a
//! project's layout through [`config`] without building anything.

pub mod config;
pub mod git;
pub mod sysroot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Created a new project, file, or directory.
    Created,
    /// Fetching a git dependency into the cache.
    Fetching,
    /// Compiling a project or dependency.
    Compiling,
    /// Finished compiling a project or dependency.
    Finished,
    /// Running a built executable.
    Running,
    /// A non-fatal warning emitted by a build script.
    Warning,

    Error,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use colored::Colorize;

        let width = 10;

        match self {
            Status::Created   => write!(f, "{:>width$}", "Created".green()),
            Status::Fetching  => write!(f, "{:>width$}", "Fetching".cyan()),
            Status::Compiling => write!(f, "{:>width$}", "Compiling".blue()),
            Status::Finished  => write!(f, "{:>width$}", "Finished".green()),
            Status::Running   => write!(f, "{:>width$}", "Running".green()),
            Status::Warning   => write!(f, "{:>width$}", "Warning".yellow()),
            Status::Error     => write!(f, "{:>width$}", "Error".red()),
        }
    }
}

pub fn status(verb: Status, detail: impl std::fmt::Display) {
    if verb == Status::Error {
        eprintln!("{} {}", verb, detail);
    } else {
        println!("{} {}", verb, detail);
    }
}
