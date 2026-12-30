//! Translations of the shared library cache for ARM64 programs on `x86_64` computers.
//!
//! The loader of the runtime image translates ARM64 code while a program runs. Without help every program
//! translates the same system libraries again. The loader can record which parts of the cache programs use,
//! and translate these parts once into files next to the cache. All programs then map these files.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::dyld_cache::worker_command;
use crate::guest_abi::{AbiGuestArch, AbiHostArch};
use crate::host_check::current_host_arch;
use crate::manifest::{CONTAINER_DYLD_CACHE_MOUNT, DiscoveredRuntime};
use crate::prepare::{resolve_exe_preflight, run_worker};
use crate::{ContainerEngine, PreparedRuntimeManifest};

/// Programs add to this file if it exists. The loader removes it after translating.
pub(crate) const RECORDED: &str = "recorded";
/// The list of parts that the loader keeps for the next translation.
const BLOCKS: &str = "blocks";

/// What is needed to translate with the loader of a runtime image.
#[derive(Debug, Clone)]
pub struct TranslateInput<'a> {
    pub engine: ContainerEngine,
    pub image: &'a str,
    pub env_vars: &'a BTreeMap<String, String>,
}

/// The shared cache of an installed runtime whose code must be translated on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheTranslations {
    cache: PathBuf,
}

impl CacheTranslations {
    /// `None` if programs of the runtime run without translation, or if the cache belongs to somebody else.
    #[must_use]
    pub fn of(runtime: &DiscoveredRuntime) -> Option<Self> {
        Self::on(
            current_host_arch(),
            &runtime.prepared_dir,
            &runtime.manifest,
        )
    }

    fn on(
        host: AbiHostArch,
        prepared_dir: &Path,
        manifest: &PreparedRuntimeManifest,
    ) -> Option<Self> {
        let translated =
            host == AbiHostArch::X86_64 && manifest.simulator_arch == AbiGuestArch::Arm64;
        let cache = &manifest.dyld_cache.as_ref()?.path;
        (translated && cache.starts_with(prepared_dir)).then(|| Self {
            cache: cache.clone(),
        })
    }

    /// Whether no program of this cache was recorded yet.
    #[must_use]
    pub fn need_recording(&self) -> bool {
        !self.cache.join(BLOCKS).exists()
    }

    /// Let programs of devices that start from now on record what they use.
    ///
    /// # Errors
    /// Returns an error if the file for the recording cannot be made.
    pub fn start_recording(&self) -> Result<(), String> {
        let path = self.cache.join(RECORDED);
        let fail = |e: std::io::Error| format!("record in `{}`: {e}", path.display());
        fs::File::create(&path).map_err(fail)?;
        // Some programs run as another user of the container.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).map_err(fail)
    }

    /// Translate what was recorded now or for an earlier image. Does nothing without a recording.
    ///
    /// No device may use the runtime during the call.
    ///
    /// # Errors
    /// Returns an error if the image cannot translate. Programs then translate for themselves.
    pub fn translate(
        &self,
        input: &TranslateInput<'_>,
        on_progress: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let recorded = fs::metadata(self.cache.join(RECORDED)).is_ok_and(|file| file.len() > 0);
        if !recorded {
            self.stop_recording()?;
            if self.need_recording() {
                return Ok(());
            }
        }
        let mut issues = Vec::new();
        let engine = resolve_exe_preflight(input.env_vars, input.engine.as_str(), &mut issues)
            .ok_or_else(|| issues.join(", "))?;
        on_progress(
            "Translating the system libraries, so that programs start faster (about a minute)",
        );
        let mounts = [(self.cache.as_path(), CONTAINER_DYLD_CACHE_MOUNT, "rw,z")];
        let command = worker_command(&engine, input, "translate-cache", input.image, &mounts)?;
        let translated = run_worker(command, on_progress);
        // Devices must not keep recording after a failure.
        let stopped = self.stop_recording();
        translated.and(stopped)
    }

    fn stop_recording(&self) -> Result<(), String> {
        let path = self.cache.join(RECORDED);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(format!("remove `{}`: {e}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::prepare::tests::{fresh_dir, seed_exec};

    fn manifest(arch: &str, cache: &Path) -> PreparedRuntimeManifest {
        serde_json::from_value(serde_json::json!({
            "schema": "xsim-prepared-runtime-v1",
            "engine": "podman",
            "image": "image",
            "runtime_root": "/ios",
            "runtime_version": "26.5",
            "runtime_build": "23F77",
            "simulator_arch": arch,
            "coresim": { "coresim_root": "/coresim", "device_type_name": "iPhone 17e" },
            "catalog": { "catalog_sha256": "c", "entitlements_sha256": "e" },
            "overlay": { "overlay_dir": "/overlay" },
            "dyld_cache": { "path": cache }
        }))
        .unwrap()
    }

    #[test]
    fn only_arm64_programs_on_x86_64_with_their_own_cache_are_translated() {
        let (runtime, cache) = (Path::new("/rt"), Path::new("/rt/dyld-cache"));
        let of = |host, arch, cache| CacheTranslations::on(host, runtime, &manifest(arch, cache));
        assert!(of(AbiHostArch::X86_64, "arm64", cache).is_some());
        assert_eq!(of(AbiHostArch::X86_64, "x86_64", cache), None);
        assert_eq!(of(AbiHostArch::Aarch64, "arm64", cache), None);
        assert_eq!(of(AbiHostArch::X86_64, "arm64", Path::new("/other")), None);
    }

    #[test]
    fn a_recording_is_translated_once_and_kept_for_later_images() {
        let root = fresh_dir("translations");
        let (cache, bin) = (root.join("dyld-cache"), root.join("bin"));
        fs::create_dir(&cache).unwrap();
        let log = root.join("log");
        let env = BTreeMap::from([("PATH".to_owned(), bin.display().to_string())]);
        let engine = |exit: u8| {
            let body = format!(
                "#!/bin/sh\necho \"$*\" >>'{}'\nexit {exit}\n",
                log.display()
            );
            seed_exec(&bin, "podman", &body);
        };
        let input = TranslateInput {
            engine: ContainerEngine::Podman,
            image: "image@sha256:fixture",
            env_vars: &env,
        };
        let translations = CacheTranslations {
            cache: cache.clone(),
        };
        let translate = || translations.translate(&input, &mut |_| {});
        let runs = || fs::read_to_string(&log).map_or(0, |log| log.lines().count());

        engine(0);
        assert!(translations.need_recording());
        assert_eq!(translate(), Ok(()));
        translations.start_recording().unwrap();
        let recorded = cache.join(RECORDED);
        assert_eq!(fs::metadata(&recorded).unwrap().mode() & 0o777, 0o666);
        assert_eq!(translate(), Ok(()), "no program recorded anything");
        assert!(!recorded.exists());
        assert_eq!(runs(), 0);

        fs::write(&recorded, "blocks").unwrap();
        assert_eq!(translate(), Ok(()));
        let args = fs::read_to_string(&log).unwrap();
        assert_eq!(args.matches(" -v ").count(), 1, "{args}");
        assert!(args.contains(":/var/lib/xsim/dyld-cache:rw,z"), "{args}");
        assert!(args.contains("--network=none"), "{args}");
        assert!(args.contains("prepare_worker.py translate-cache"), "{args}");

        // The loader keeps its list. A refresh for another image needs no new recording.
        fs::write(cache.join(BLOCKS), "blocks").unwrap();
        assert!(!translations.need_recording());
        assert_eq!(translate(), Ok(()));
        assert_eq!(runs(), 2);

        engine(1);
        fs::write(&recorded, "blocks").unwrap();
        assert!(translate().is_err());
        assert!(!recorded.exists(), "devices would record forever");
        fs::remove_dir_all(root).unwrap();
    }
}
