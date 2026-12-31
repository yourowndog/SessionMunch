//! Compiles the lifecycle-hook scripts in `hooks/` into the binary, so an
//! install that ships only the executable can still set up an agent.

// Cargo hands a build script its inputs only through the environment.
#![allow(clippy::disallowed_methods)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

fn main() -> io::Result<()> {
    let hooks = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by cargo"))
        .join("../../hooks")
        .canonicalize()?;
    println!("cargo:rerun-if-changed={}", hooks.display());

    let mut files = Vec::new();
    collect(&hooks, &mut files)?;
    files.sort();

    let mut table = String::from("&[\n");
    for file in files {
        let name = file
            .strip_prefix(&hooks)
            .expect("collected under the root")
            .to_string_lossy()
            .replace('\\', "/");
        writeln!(table, "    ({name:?}, include_bytes!({file:?})),").expect("write to String");
    }
    table.push(']');
    let out = PathBuf::from(env::var("OUT_DIR").expect("set by cargo"));
    fs::write(out.join("hook_scripts.rs"), table)
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect(&path, files)?;
        } else if path
            .extension()
            .is_some_and(|ext| ext == "sh" || ext == "ps1")
        {
            files.push(path);
        }
    }
    Ok(())
}
