//! `simctl --set <folder>`: simulators that are kept apart from the usual ones, as test tools do.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use xsim_core::env::{ENV_STATE_DIR, XsimPaths};
use xsim_simctl::SimctlParseError;

/// Sets that Xcode's tools name instead of giving a folder.
const NAMED: [&str; 2] = ["testing", "previews"];

/// Take the options before the subcommand from `rest`, and return the environment they stand for.
///
/// `Ok(None)` means that there were none.
pub(crate) fn take_options(
    rest: &mut Vec<String>,
    env_vars: &BTreeMap<String, String>,
) -> Result<Option<BTreeMap<String, String>>, SimctlParseError> {
    let mut set = None;
    let mut used = 0;
    while let Some(arg) = rest.get(used) {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        match name {
            "--set" | "--profiles" => {}
            _ => break,
        }
        let value = inline.or_else(|| rest.get(used + 1).map(String::as_str));
        let value = value.filter(|value| !value.is_empty());
        if name == "--profiles" {
            return Err(match value {
                Some(folder) if !Path::new(folder).exists() => SimctlParseError::WrongValue(
                    format!("Provided profiles path does not exist: {folder}"),
                ),
                _ => SimctlParseError::Unsupported("--profiles"),
            });
        }
        let no_folder = || SimctlParseError::UnknownSubcommand("--set".to_owned());
        set = Some(value.ok_or_else(no_folder)?.to_owned());
        used += if inline.is_some() { 1 } else { 2 };
    }
    let Some(set) = set else {
        return Ok(None);
    };
    let folder = folder_of(&set, env_vars)?;
    let folder = folder
        .to_str()
        .ok_or_else(|| SimctlParseError::MissingSet(set.clone()))?;
    let mut env_vars = env_vars.clone();
    env_vars.insert(ENV_STATE_DIR.to_owned(), folder.to_owned());
    rest.drain(..used);
    Ok(Some(env_vars))
}

fn folder_of(set: &str, env_vars: &BTreeMap<String, String>) -> Result<PathBuf, SimctlParseError> {
    let missing = || SimctlParseError::MissingSet(set.to_owned());
    if NAMED.contains(&set) {
        let usual = XsimPaths::from_env_map(env_vars).map_err(|_| missing())?;
        return Ok(usual.state_dir.join("sets").join(set));
    }
    // A mistyped folder would otherwise look like a set without devices.
    let folder = std::path::absolute(Path::new(set)).map_err(|_| missing())?;
    if folder.is_dir() {
        Ok(folder)
    } else {
        Err(missing())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(args: &str) -> Result<(Option<String>, String), SimctlParseError> {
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
            ("--set /usr list -j", Some("/usr"), "list -j"),
            ("--set=/usr/bin list", Some("/usr/bin"), "list"),
            ("--set testing list", Some("/state/sets/testing"), "list"),
            ("--set previews list", Some("/state/sets/previews"), "list"),
            ("--set /usr --set /tmp list", Some("/tmp"), "list"),
            ("--set /usr", Some("/usr"), ""),
            // After the subcommand, everything belongs to it.
            ("spawn booted x --set /a", None, "spawn booted x --set /a"),
        ] {
            let expected = (state.map(str::to_owned), rest.to_owned());
            assert_eq!(taken(args), Ok(expected), "{args}");
        }
        let (relative, _) = taken("--set src list").unwrap();
        let relative = PathBuf::from(relative.unwrap());
        assert!(relative.is_absolute() && relative.ends_with("src"));
    }

    #[test]
    fn a_missing_set_is_refused_the_way_apple_does() {
        for (args, code, stderr) in [
            ("--set", 1, ""),
            ("--set=", 1, ""),
            ("--set= list", 1, ""),
            (
                "--set /no/such/set list",
                1,
                "Provided set path does not exist: /no/such/set\n",
            ),
            ("--profiles / list", 1, "--profiles is not supported\n"),
            (
                "--profiles /p list",
                1,
                "Provided profiles path does not exist: /p\n",
            ),
        ] {
            let outcome = taken(args).unwrap_err().outcome();
            assert_eq!(
                (outcome.exit_code, outcome.stderr.as_str()),
                (code, stderr),
                "{args}"
            );
            assert_eq!(outcome.stdout.is_empty(), !stderr.is_empty(), "{args}");
        }
    }
}
