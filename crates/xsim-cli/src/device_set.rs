//! `simctl --set <folder>`: simulators that are kept apart from the usual ones, as test tools do.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use xsim_core::env::{ENV_STATE_DIR, XsimPaths};

/// Sets that Xcode's tools name instead of giving a folder.
const NAMED: [&str; 2] = ["testing", "previews"];

/// Take the options before the subcommand from `rest`, and return the environment they stand for.
///
/// `Ok(None)` means that there were none.
pub(crate) fn take_options(
    rest: &mut Vec<String>,
    env_vars: &BTreeMap<String, String>,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let mut set = None;
    let mut used = 0;
    while let Some(arg) = rest.get(used) {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        match name {
            "--set" => {}
            "--profiles" => return Err("--profiles is not supported".to_owned()),
            _ => break,
        }
        let value = inline.or_else(|| rest.get(used + 1).map(String::as_str));
        let value = value.filter(|value| !value.is_empty());
        set = Some(value.ok_or("--set needs a folder")?.to_owned());
        used += if inline.is_some() { 1 } else { 2 };
    }
    let Some(set) = set else {
        return Ok(None);
    };
    let folder = folder_of(&set, env_vars)?;
    let folder = folder
        .to_str()
        .ok_or("--set needs a folder with a readable name")?;
    let mut env_vars = env_vars.clone();
    env_vars.insert(ENV_STATE_DIR.to_owned(), folder.to_owned());
    rest.drain(..used);
    Ok(Some(env_vars))
}

fn folder_of(set: &str, env_vars: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    if NAMED.contains(&set) {
        let usual = XsimPaths::from_env_map(env_vars).map_err(|err| err.to_string())?;
        return Ok(usual.state_dir.join("sets").join(set));
    }
    std::path::absolute(Path::new(set)).map_err(|err| format!("--set {set}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(args: &str) -> Result<(Option<String>, String), String> {
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/home/u".to_owned()),
            (ENV_STATE_DIR.to_owned(), "/state".to_owned()),
        ]);
        let mut rest: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
        let env = take_options(&mut rest, &env)?;
        let state = env.map(|env| env.get(ENV_STATE_DIR).unwrap().clone());
        Ok((state, rest.join(" ")))
    }

    #[test]
    fn a_set_is_another_state_folder() {
        for (args, state, rest) in [
            ("list devices", None, "list devices"),
            ("--set /a list -j", Some("/a"), "list -j"),
            ("--set=/a/b list", Some("/a/b"), "list"),
            ("--set testing list", Some("/state/sets/testing"), "list"),
            ("--set previews list", Some("/state/sets/previews"), "list"),
            ("--set /a --set /b list", Some("/b"), "list"),
            ("--set /a", Some("/a"), ""),
            // After the subcommand, everything belongs to it.
            ("spawn booted x --set /a", None, "spawn booted x --set /a"),
        ] {
            let expected = (state.map(str::to_owned), rest.to_owned());
            assert_eq!(taken(args), Ok(expected), "{args}");
        }
        let (relative, _) = taken("--set folder list").unwrap();
        let relative = PathBuf::from(relative.unwrap());
        assert!(relative.is_absolute() && relative.ends_with("folder"));
        for bad in ["--set", "--set=", "--set= list", "--profiles /p list"] {
            assert!(taken(bad).is_err(), "{bad}");
        }
    }
}
