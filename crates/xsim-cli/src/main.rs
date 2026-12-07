#![forbid(unsafe_code)]
//! Binary entry point for `xsim`.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, Write};
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut env_vars = BTreeMap::new();
    for (k, v) in env::vars_os() {
        if let (Some(key), Some(val)) = (k.to_str(), v.to_str()) {
            env_vars.insert(key.to_owned(), val.to_owned());
        }
    }
    let outcome = xsim_cli::run_cli(&args, &env_vars);
    let _ = io::stdout().write_all(outcome.stdout.as_bytes());
    let _ = io::stderr().write_all(outcome.stderr.as_bytes());
    process::exit(outcome.exit_code);
}
