//! Unencrypted install fixtures use synthetic headers and payloads only.
#![cfg(test)]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use plist::Value;
use serde_json::json;
use sha2::{Digest, Sha256};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::ipa::{TargetArch, prepare_install_app, target_arch};
use xsim_simctl::parse_simctl_args;
use xsim_simctl::store::{
    DeviceSet, StoredDevice, device_layout, generate_uuid_v4_upper, save_device_set,
};

const X86: u32 = 0x0100_0007;
const ARM: u32 = 0x0100_000c;
const BUILD: usize = 32 + 72 + 72;
const CRYPT: usize = BUILD + 24;
const SIGN: usize = CRYPT + 24;
const TEXT_SIZE: usize = 4096;
const CODE_SIZE: usize = TEXT_SIZE + 128;

struct Fixture(PathBuf);

impl Fixture {
    #[expect(clippy::disallowed_methods, reason = "isolated offline fixture root")]
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("xsim-ipa-{}", generate_uuid_v4_upper().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn app(&self, image: &[u8], platform: &str) -> PathBuf {
        let app = self.0.join("Payload/Sample.app");
        fs::create_dir_all(&app).unwrap();
        let info = format!(
            r"<plist version='1.0'><dict>
        <key>CFBundleIdentifier</key><string>dev.test.Sample</string>
        <key>CFBundleExecutable</key><string>Sample</string>
        <key>CFBundleSupportedPlatforms</key><array><string>{platform}</string></array>
        <key>DTPlatformName</key><string>{}</string></dict></plist>",
            platform.to_ascii_lowercase()
        );
        fs::write(app.join("Info.plist"), info).unwrap();
        let exe = app.join("Sample");
        fs::write(&exe, image).unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
        app
    }

    fn archive(&self, kind: &str, extra: &str) -> PathBuf {
        let path = self.0.join(format!("sample.{kind}"));
        let script = r"
import pathlib, stat, sys, tarfile, zipfile
name, kind, extra = sys.argv[1:]
source = pathlib.Path('Payload')
if kind in ('ipa', 'zip'):
    with zipfile.ZipFile(name, 'w') as z:
        for path in source.rglob('*'):
            z.write(path)
        z.writestr('__MACOSX/Other.app/resource', b'')
        if extra == 'too-many':
            for i in range(65_537):
                z.writestr(f'__MACOSX/{i}', b'')
        elif extra == 'link':
            item = zipfile.ZipInfo('Payload/Sample.app/link')
            item.external_attr = (stat.S_IFLNK | 0o777) << 16
            z.writestr(item, b'../../outside')
        elif extra:
            z.writestr(extra, b'')
else:
    with tarfile.open(name, 'w' if kind == 'tar' else 'w:gz') as t:
        t.add(source)
        if extra == 'link':
            item = tarfile.TarInfo('Payload/Sample.app/link')
            item.type, item.linkname = tarfile.SYMTYPE, '../../outside'
            t.addfile(item)
        elif extra:
            t.addfile(tarfile.TarInfo(extra))
";
        let output = Command::new("python3")
            .args(["-I", "-c", script])
            .arg(&path)
            .args([kind, extra])
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn write32(bytes: &mut [u8], offset: usize, word: u32) {
    bytes[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
}

fn le(bytes: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap())
}

fn be(bytes: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap())
}

fn macho(cpu: u32, platform: u32, signed: bool) -> Vec<u8> {
    let mut bytes = vec![0; CODE_SIZE];
    let commands = if signed { 5 } else { 4 };
    let size = if signed { SIGN + 16 } else { SIGN };
    for (pos, value) in [
        (0, 0xfeed_facf),
        (4, cpu),
        (12, 2),
        (16, commands),
        (20, u32::try_from(size - 32).unwrap()),
        (32, 0x19),
        (36, 72),
        (32 + 48, 4096),
        (104, 0x19),
        (108, 72),
        (104 + 40, 4096),
        (104 + 48, 128),
        (BUILD, 0x32),
        (BUILD + 4, 24),
        (BUILD + 8, platform),
        (CRYPT, 0x2c),
        (CRYPT + 4, 24),
    ] {
        write32(&mut bytes, pos, value);
    }
    bytes[40..46].copy_from_slice(b"__TEXT");
    bytes[112..122].copy_from_slice(b"__LINKEDIT");
    bytes[1024..CODE_SIZE].fill(0x5a);
    if signed {
        write32(&mut bytes, SIGN, 0x1d);
        write32(&mut bytes, SIGN + 4, 16);
        write32(&mut bytes, SIGN + 8, u32::try_from(CODE_SIZE).unwrap());
        write32(&mut bytes, SIGN + 12, 256);
        bytes.extend_from_slice(&[0xaa; 256]);
    }
    bytes
}

fn fat(wide: bool, cpus: &[u32]) -> Vec<u8> {
    let magic: u32 = if wide { 0xcafe_babf } else { 0xcafe_babe };
    let mut bytes = magic.to_be_bytes().to_vec();
    bytes.extend_from_slice(&u32::try_from(cpus.len()).unwrap().to_be_bytes());
    for (i, cpu) in cpus.iter().enumerate() {
        bytes.extend_from_slice(&cpu.to_be_bytes());
        bytes.extend_from_slice(&[0; 4]);
        for value in [4096 + i * CODE_SIZE, CODE_SIZE] {
            if wide {
                bytes.extend_from_slice(&u64::try_from(value).unwrap().to_be_bytes());
            } else {
                bytes.extend_from_slice(&u32::try_from(value).unwrap().to_be_bytes());
            }
        }
        bytes.extend_from_slice(&[0; 4]);
        if wide {
            bytes.extend_from_slice(&[0; 4]);
        }
    }
    bytes.resize(4096, 0);
    for cpu in cpus {
        bytes.extend(macho(*cpu, 7, false));
    }
    bytes
}

fn verify_signature(bytes: &[u8], cpu: u32) {
    assert_eq!(le(bytes, 0), 0xfeed_facf);
    assert_eq!(le(bytes, 4), cpu);
    assert_eq!(le(bytes, BUILD + 8), 7);
    assert_eq!(le(bytes, 16), 5);
    assert_eq!(le(bytes, 20) as usize, SIGN + 16 - 32);
    assert_eq!(le(bytes, SIGN), 0x1d);
    assert_eq!(le(bytes, SIGN + 4), 16);
    let limit = le(bytes, SIGN + 8) as usize;
    assert_eq!(limit, CODE_SIZE);
    let blob = &bytes[limit..];
    assert_eq!(le(bytes, SIGN + 12) as usize, blob.len());
    assert_eq!(le(bytes, 104 + 48) as usize, bytes.len() - TEXT_SIZE);
    assert_eq!(le(bytes, 104 + 32), if cpu == ARM { 16_384 } else { 4096 });
    assert_eq!(be(blob, 0), 0xfade_0cc0);
    assert_eq!((be(blob, 8), be(blob, 12), be(blob, 16)), (1, 0, 20));
    let cd = &blob[20..be(blob, 4) as usize];
    assert_eq!(be(cd, 0), 0xfade_0c02);
    assert_eq!(be(cd, 4) as usize, cd.len());
    assert_eq!(be(cd, 8), 0x20400);
    assert_eq!(be(cd, 12), 0x20002);
    assert_eq!(be(cd, 20), 112);
    assert_eq!(be(cd, 28), 2);
    assert_eq!(be(cd, 32) as usize, limit);
    assert_eq!(&cd[36..40], &[32, 2, 0, 12]);
    assert_eq!(be(cd, 60) as usize, limit);
    assert_eq!(be(cd, 76), 4096);
    assert_eq!(be(cd, 84), 1);
    let hashes = &cd[be(cd, 16) as usize..];
    assert_eq!(hashes.len(), 64);
    for (slot, page) in bytes[..limit].chunks(4096).enumerate() {
        assert_eq!(
            &hashes[slot * 32..slot * 32 + 32],
            &Sha256::digest(page)[..]
        );
    }
}

fn verify_plist(path: &Path) {
    let info = Value::from_file(path.join("Info.plist")).unwrap();
    let dict = info.as_dictionary().unwrap();
    assert_eq!(
        dict["CFBundleSupportedPlatforms"].as_array().unwrap()[0].as_string(),
        Some("iPhoneSimulator")
    );
    assert_eq!(dict["DTPlatformName"].as_string(), Some("iphonesimulator"));
    assert_eq!(
        dict["CFBundleIdentifier"].as_string(),
        Some("dev.test.Sample")
    );
}

#[test]
fn retags_ipa_and_refreshes_signed_and_unsigned_images_on_both_cpus() {
    for (arch, cpu) in [(TargetArch::Arm64, ARM), (TargetArch::X86_64, X86)] {
        let fixture = Fixture::new();
        let app = fixture.app(&macho(cpu, 2, true), "iPhoneOS");
        let plugin = app.join("PlugIns/Small.appex");
        fs::create_dir_all(&plugin).unwrap();
        fs::copy(app.join("Info.plist"), plugin.join("Info.plist")).unwrap();
        fs::write(plugin.join("Small"), macho(cpu, 2, false)).unwrap();
        let archive = fixture.archive("ipa", "");
        let original = fs::read(&archive).unwrap();
        let prepared = prepare_install_app(&archive, arch, &fixture.0).unwrap();
        let staged = prepared.app_path().to_owned();
        assert!(staged.starts_with(&fixture.0));
        let nested = staged.join("PlugIns/Small.appex");
        verify_signature(&fs::read(staged.join("Sample")).unwrap(), cpu);
        verify_signature(&fs::read(nested.join("Small")).unwrap(), cpu);
        verify_plist(&staged);
        verify_plist(&nested);
        assert_ne!(
            staged
                .join("Sample")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
        drop(prepared);
        assert!(!staged.exists());
        assert_eq!(fs::read(archive).unwrap(), original);
    }
}

/// The hashes in front of the code hashes, nearest slot first, and the flags of a signature.
fn special_slots(program: &[u8]) -> (Vec<Vec<u8>>, u32) {
    let cd = &program[le(program, SIGN + 8) as usize + 20..];
    let hashes = be(cd, 16) as usize;
    let slots = (1..=be(cd, 24) as usize)
        .map(|slot| cd[hashes - slot * 32..hashes - slot * 32 + 32].to_vec())
        .collect();
    (slots, be(cd, 12))
}

#[test]
fn conversion_keeps_the_seal_of_the_resources() {
    let fixture = Fixture::new();
    let app = fixture.app(&macho(X86, 2, true), "iPhoneOS");
    fs::write(app.join("Helper"), macho(X86, 2, true)).unwrap();
    let prepare = |app: &Path| prepare_install_app(app, TargetArch::X86_64, &fixture.0).unwrap();
    {
        let unsealed = prepare(&app);
        let program = fs::read(unsealed.app_path().join("Sample")).unwrap();
        assert_eq!(special_slots(&program), (Vec::new(), 0x20002));
    }
    let list = b"<plist><dict/></plist>";
    fs::create_dir(app.join("_CodeSignature")).unwrap();
    fs::write(app.join("_CodeSignature/CodeResources"), list).unwrap();
    let sealed = prepare(&app);
    let read = |name| fs::read(sealed.app_path().join(name)).unwrap();
    let info = read("Info.plist");
    assert_ne!(info, fs::read(app.join("Info.plist")).unwrap());
    let expected = [
        Sha256::digest(&info).to_vec(),
        vec![0; 32],
        Sha256::digest(list).to_vec(),
    ];
    // Only the linker's own signature may leave out the resources.
    assert_eq!(special_slots(&read("Sample")), (expected.to_vec(), 2));
    assert_eq!(special_slots(&read("Helper")), (Vec::new(), 0x20002));
}

/// A signature with nothing but the two forms of an app's rights.
fn signature_with_rights(text: &[u8], binary: &[u8]) -> Vec<u8> {
    let words = [0xfade_0cc0, 28 + text.len() + binary.len(), 2, 5, 28, 7];
    let words = words.map(|word| u32::try_from(word).unwrap());
    let mut blob = words.map(u32::to_be_bytes).as_flattened().to_vec();
    blob.extend(u32::try_from(28 + text.len()).unwrap().to_be_bytes());
    [&blob, text, binary].concat()
}

#[test]
fn conversion_keeps_the_rights_of_the_app() {
    let blob = |magic: u32, body: &[u8]| {
        let len = u32::try_from(body.len() + 8).unwrap();
        [&magic.to_be_bytes()[..], &len.to_be_bytes(), body].concat()
    };
    let text = blob(
        0xfade_7171,
        b"<plist><dict><key>own</key><true/></dict></plist>",
    );
    let binary = blob(0xfade_7172, b"binary form");
    let mut program = macho(X86, 2, true);
    program.truncate(CODE_SIZE);
    program.extend(signature_with_rights(&text, &binary));
    let size = u32::try_from(program.len() - CODE_SIZE).unwrap();
    write32(&mut program, SIGN + 12, size);
    let fixture = Fixture::new();
    let app = fixture.app(&program, "iPhoneOS");
    let prepared = prepare_install_app(&app, TargetArch::X86_64, &fixture.0).unwrap();
    let signed = fs::read(prepared.app_path().join("Sample")).unwrap();
    let signature = &signed[CODE_SIZE..];
    assert_eq!(be(signature, 8), 3);
    for (entry, slot, expected) in [(1, 5, &text), (2, 7, &binary)] {
        assert_eq!(be(signature, 12 + entry * 8), slot);
        let kept = &signature[be(signature, 16 + entry * 8) as usize..];
        assert!(kept.starts_with(expected));
    }
    let directory = &signature[be(signature, 16) as usize..];
    let hashes = be(directory, 16) as usize;
    let special = |slot: usize| &directory[hashes - slot * 32..][..32];
    assert_eq!((be(directory, 12), be(directory, 24)), (2, 7));
    assert_eq!(special(5), &Sha256::digest(&text)[..]);
    assert_eq!(special(7), &Sha256::digest(&binary)[..]);
    for unused in [1, 2, 3, 4, 6] {
        assert_eq!(special(unused), [0; 32]);
    }
    assert_eq!(
        &directory[hashes..hashes + 32],
        &Sha256::digest(&signed[..4096])[..]
    );
}

/// The name that a signature gives to its program.
fn signed_name(program: &[u8]) -> String {
    let signature = &program[le(program, SIGN + 8) as usize..];
    let directory = &signature[be(signature, 16) as usize..];
    let name = &directory[be(directory, 20) as usize..];
    let end = name.iter().position(|byte| *byte == 0).unwrap();
    String::from_utf8(name[..end].to_vec()).unwrap()
}

/// A signature with nothing but the name of the program, `at` its usual offset or another one.
fn signature_with_name(name: &[u8], at: u32) -> Vec<u8> {
    let length = u32::try_from(44 + name.len()).unwrap();
    let words = [0xfade_0cc0, 20 + length, 1, 0, 20, 0xfade_0c02, length];
    let words = words.into_iter().chain([0x20400, 2, 44, at, 0, 0, 0, 0, 0]);
    let mut blob: Vec<u8> = words.flat_map(u32::to_be_bytes).collect();
    blob.extend_from_slice(name);
    blob
}

/// Install a device build with this signature, and return the name in the new one.
fn name_after_conversion(signature: &[u8], program: &str) -> String {
    let mut image = macho(X86, 2, true);
    image.truncate(CODE_SIZE);
    image.extend(signature);
    write32(
        &mut image,
        SIGN + 12,
        u32::try_from(signature.len()).unwrap(),
    );
    let fixture = Fixture::new();
    let app = fixture.app(&image, "iPhoneOS");
    fs::write(app.join("Helper"), &image).unwrap();
    let prepared = prepare_install_app(&app, TargetArch::X86_64, &fixture.0).unwrap();
    signed_name(&fs::read(prepared.app_path().join(program)).unwrap())
}

#[test]
fn conversion_keeps_the_name_in_the_signature() {
    // iOS knows a running app by this name. With another one, it takes the app for a second user of
    // its app groups and keeps their data for ever.
    let signature = signature_with_name(b"dev.test.Other\0", 44);
    for program in ["Sample", "Helper"] {
        assert_eq!(name_after_conversion(&signature, program), "dev.test.Other");
    }
}

#[test]
fn a_program_without_a_signed_name_gets_the_one_of_its_bundle() {
    let damaged = [
        vec![0xaa; 256],
        signature_with_name(b"\0", 44),
        signature_with_name(b"no end", 44),
        signature_with_name(b"dev.test.Other\0", 4096),
        signature_with_name(b"dev.test.Other\0", u32::MAX),
        signature_with_name(b"\xff\xfe\0", 44),
    ];
    for signature in damaged {
        assert_eq!(
            name_after_conversion(&signature, "Sample"),
            "dev.test.Sample"
        );
        // Not the main program of the bundle.
        assert_eq!(name_after_conversion(&signature, "Helper"), "Helper");
    }
}

#[test]
fn a_damaged_signature_has_no_rights() {
    // Offsets and lengths that lead outside the signature, or to something else than rights.
    for (at, word) in [
        (12, 9),
        (16, 0xffff_fff0),
        (28, 0xfade_0c02),
        (32, 0xffff_ffff),
        (32, 4),
    ] {
        let text = [0xfa, 0xde, 0x71, 0x71, 0, 0, 0, 12, 1, 2, 3, 4];
        let mut signature = signature_with_rights(&text, &[]);
        signature[at..at + 4].copy_from_slice(&u32::to_be_bytes(word));
        let mut program = macho(X86, 2, true);
        program.truncate(CODE_SIZE);
        write32(
            &mut program,
            SIGN + 12,
            u32::try_from(signature.len()).unwrap(),
        );
        program.extend(signature);
        let fixture = Fixture::new();
        let app = fixture.app(&program, "iPhoneOS");
        let prepared = prepare_install_app(&app, TargetArch::X86_64, &fixture.0).unwrap();
        verify_signature(&fs::read(prepared.app_path().join("Sample")).unwrap(), X86);
    }
}

#[test]
fn xcarchive_stages_only_the_top_level_app_on_both_cpus() {
    for (arch, cpu) in [(TargetArch::Arm64, ARM), (TargetArch::X86_64, X86)] {
        let fixture = Fixture::new();
        let archive = fixture.0.join("Sample.xcarchive");
        let apps = archive.join("Products/Applications");
        fs::create_dir_all(apps.join("Support/Other.app")).unwrap();
        fs::create_dir_all(archive.join("Other.app")).unwrap();
        let image = macho(cpu, 2, true);
        let app = apps.join("Sample.app");
        fs::rename(fixture.app(&image, "iPhoneOS"), &app).unwrap();
        let prepared = prepare_install_app(&archive, arch, &fixture.0).unwrap();
        verify_plist(prepared.app_path());
        verify_signature(&fs::read(prepared.app_path().join("Sample")).unwrap(), cpu);
        assert_eq!(fs::read(app.join("Sample")).unwrap(), image);
        drop(prepared);
        let simulator = fixture.app(&macho(cpu, 7, true), "iPhoneSimulator");
        fs::remove_dir_all(&app).unwrap();
        fs::rename(simulator, &app).unwrap();
        let prepared = prepare_install_app(&archive, arch, &fixture.0).unwrap();
        assert_eq!(prepared.app_path(), app.canonicalize().unwrap());
    }
}

fn reject_xcarchive(fixture: &Fixture, archive: &Path, message: &str) {
    let err = prepare_install_app(archive, TargetArch::Arm64, &fixture.0)
        .unwrap_err()
        .to_string();
    assert!(err.contains(message), "{err}");
}

#[test]
fn xcarchive_requires_applications_and_exactly_one_app_directory() {
    let fixture = Fixture::new();
    let archive = fixture.0.join("Sample.xcarchive");
    let apps = archive.join("Products/Applications");
    fs::create_dir(&archive).unwrap();
    reject_xcarchive(&fixture, &archive, "Products");
    fs::create_dir(archive.join("Products")).unwrap();
    reject_xcarchive(&fixture, &archive, "Products/Applications");
    fs::create_dir_all(apps.join("Support/Nested.app")).unwrap();
    fs::write(apps.join("File.app"), "").unwrap();
    reject_xcarchive(&fixture, &archive, "no .app");
    fs::create_dir(apps.join("First.app")).unwrap();
    fs::create_dir(apps.join("Second.app")).unwrap();
    reject_xcarchive(&fixture, &archive, "multiple .app");
}

#[test]
fn xcarchive_rejects_escaping_symlinks_at_every_level() {
    for component in [
        "",
        "Products",
        "Products/Applications",
        "Products/Applications/Sample.app",
    ] {
        let fixture = Fixture::new();
        let archive = fixture.0.join("Sample.xcarchive");
        let apps = archive.join("Products/Applications");
        fs::create_dir_all(&apps).unwrap();
        fs::rename(
            fixture.app(&macho(ARM, 7, true), "iPhoneSimulator"),
            apps.join("Sample.app"),
        )
        .unwrap();
        let link = if component.is_empty() {
            archive.clone()
        } else {
            archive.join(component)
        };
        let outside = fixture.0.join("Sample.xcarchive-outside");
        fs::rename(&link, &outside).unwrap();
        symlink(outside, link).unwrap();
        reject_xcarchive(&fixture, &archive.join(""), "symlink");
    }
}

#[test]
fn raw_device_app_changes_only_in_private_staging() {
    let fixture = Fixture::new();
    let image = macho(ARM, 2, false);
    let app = fixture.app(&image, "iPhoneOS");
    let original_info = fs::read(app.join("Info.plist")).unwrap();
    let prepared = prepare_install_app(&app, TargetArch::Arm64, &fixture.0).unwrap();
    let staged = prepared.app_path().to_path_buf();
    assert_ne!(staged, app);
    let scratch = staged.parent().unwrap();
    assert_eq!(scratch.parent(), Some(fixture.0.as_path()));
    assert_eq!(
        scratch.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    verify_signature(&fs::read(staged.join("Sample")).unwrap(), ARM);
    verify_plist(&staged);
    drop(prepared);
    assert!(!scratch.exists());
    assert_eq!(fs::read(app.join("Info.plist")).unwrap(), original_info);
    assert_eq!(fs::read(app.join("Sample")).unwrap(), image);
}

#[test]
fn simulator_and_java_resources_pass_through_without_copy() {
    let fixture = Fixture::new();
    let image = macho(X86, 7, true);
    let app = fixture.app(&image, "iPhoneSimulator");
    fs::write(app.join("A.class"), b"\xca\xfe\xba\xbe\0\0\0=java").unwrap();
    let prepared = prepare_install_app(&app, TargetArch::X86_64, &fixture.0).unwrap();
    assert_eq!(prepared.app_path(), app);
    assert_eq!(fs::read(app.join("Sample")).unwrap(), image);
    for kind in ["zip", "tar", "tgz", "tar.gz"] {
        let archive = fixture.archive(kind, "");
        let staged = prepare_install_app(&archive, TargetArch::X86_64, &fixture.0).unwrap();
        assert_eq!(fs::read(staged.app_path().join("Sample")).unwrap(), image);
    }
}

#[test]
fn thins_both_universal_formats_and_signs_simulator_slices() {
    for wide in [false, true] {
        let fixture = Fixture::new();
        let original = fat(wide, &[X86, ARM]);
        let app = fixture.app(&original, "iPhoneSimulator");
        for (arch, cpu) in [(TargetArch::Arm64, ARM), (TargetArch::X86_64, X86)] {
            let prepared = prepare_install_app(&app, arch, &fixture.0).unwrap();
            verify_signature(&fs::read(prepared.app_path().join("Sample")).unwrap(), cpu);
            assert_eq!(fs::read(app.join("Sample")).unwrap(), original);
        }
    }
}

#[test]
fn reports_missing_architecture_for_thin_and_fat_binaries() {
    for image in [macho(ARM, 2, false), fat(false, &[ARM]), fat(true, &[ARM])] {
        let fixture = Fixture::new();
        let app = fixture.app(&image, "iPhoneOS");
        let err = prepare_install_app(&app, TargetArch::X86_64, &fixture.0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("found arm64, expected x86_64"), "{err}");
    }
}

#[test]
fn refuses_fairplay_for_both_commands_without_mutation() {
    for command in [0x21, 0x2c] {
        let fixture = Fixture::new();
        let mut image = macho(X86, 2, false);
        write32(&mut image, CRYPT, command);
        write32(&mut image, CRYPT + 16, 1);
        let app = fixture.app(&image, "iPhoneOS");
        let err = prepare_install_app(&app, TargetArch::X86_64, &fixture.0)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("FairPlay") && err.contains("unencrypted"),
            "{err}"
        );
        assert_eq!(fs::read(app.join("Sample")).unwrap(), image);
    }
}

#[test]
fn refuses_legacy_foreign_and_malformed_images() {
    let fixture = Fixture::new();
    for (offset, value, message) in [
        (BUILD, 0x25, "predates LC_BUILD_VERSION"),
        (BUILD + 8, 1, "platform 1"),
        (BUILD + 4, 8, "LC_BUILD_VERSION"),
        (CRYPT + 4, 8, "truncated"),
        (CRYPT + 4, u32::MAX, "load command"),
        (20, u32::MAX, "truncated"),
        (SIGN, 0x5555, "header padding"),
    ] {
        let mut image = macho(X86, 2, false);
        write32(&mut image, offset, value);
        let app = fixture.app(&image, "iPhoneOS");
        let err = prepare_install_app(&app, TargetArch::X86_64, &fixture.0)
            .unwrap_err()
            .to_string();
        assert!(err.contains(message), "{err}");
    }
    let mut image = fat(true, &[ARM]);
    image[16..24].fill(0xff);
    let app = fixture.app(&image, "iPhoneOS");
    assert!(prepare_install_app(&app, TargetArch::Arm64, &fixture.0).is_err());
}

#[test]
fn oversized_universal_slice_is_rejected_before_reading_the_sparse_file() {
    let fixture = Fixture::new();
    let mut image = fat(true, &[ARM]);
    let len = 512 * 1024 * 1024 + 1_u64;
    image[24..32].copy_from_slice(&len.to_be_bytes());
    let app = fixture.app(&image, "iPhoneSimulator");
    fs::File::options()
        .write(true)
        .open(app.join("Sample"))
        .unwrap()
        .set_len(4096 + len)
        .unwrap();
    let err = prepare_install_app(&app, TargetArch::Arm64, &fixture.0).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("Mach-O slice exceeds size limit"),
        "{err}"
    );
}

#[test]
fn archive_entry_limit_counts_even_skipped_members_and_cleans_staging() {
    let fixture = Fixture::new();
    fixture.app(&macho(X86, 7, false), "iPhoneSimulator");
    let archive = fixture.archive("ipa", "too-many");
    let scratch = fixture.0.join("scratch");
    let err = prepare_install_app(&archive, TargetArch::X86_64, &scratch).unwrap_err();
    assert!(err.to_string().contains("entry count limit"), "{err}");
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
}

#[test]
fn rejects_unsafe_members_before_extraction_and_requires_one_app() {
    let fixture = Fixture::new();
    let app = fixture.app(&macho(X86, 7, false), "iPhoneSimulator");
    for kind in ["zip", "tar"] {
        for entry in ["../outside", "folder/../../outside", "/outside", "link"] {
            let archive = fixture.archive(kind, entry);
            let err = prepare_install_app(&archive, TargetArch::X86_64, &fixture.0)
                .unwrap_err()
                .to_string();
            assert!(err.contains("unsafe archive entry"), "{err}");
        }
        let archive = fixture.archive(kind, "Extra.app/file");
        let err = prepare_install_app(&archive, TargetArch::X86_64, &fixture.0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("multiple .app"), "{err}");
    }
    fs::remove_dir_all(app).unwrap();
    let archive = fixture.archive("zip", "file");
    let err = prepare_install_app(&archive, TargetArch::X86_64, &fixture.0)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no .app"), "{err}");
}

fn offline_device(fixture: &Fixture, cpu: u32) -> (SimctlContext, String) {
    let paths = XsimPaths {
        apple_store: fixture.0.join("apple"),
        runtimes_dir: fixture.0.join("runtimes"),
        state_dir: fixture.0.join("state"),
    };
    let runtime = paths.runtimes_dir.join("RuntimeRoot");
    fs::create_dir_all(runtime.join("sbin")).unwrap();
    // Apple's runtime binaries hold both architectures, so only the manifest says which one runs.
    fs::write(runtime.join("sbin/launchd_sim"), [0xca, 0xfe, 0xba, 0xbe]).unwrap();
    let manifest = json!({
        "simulator_arch": if cpu == ARM { "arm64" } else { "x86_64" },
        "schema":"xsim-prepared-runtime-v1","engine":"podman","image":"fixture",
        "runtime_root": runtime, "runtime_version":"26.5","runtime_build":"23F77",
        "coresim":{"coresim_root":runtime,"device_type_name":"iPhone 17e"},
        "catalog":{"catalog_sha256":"","entitlements_sha256":""},
        "overlay":{"overlay_dir":runtime}
    });
    fs::write(
        paths.runtimes_dir.join("prepared-manifest.json"),
        manifest.to_string(),
    )
    .unwrap();
    let udid = generate_uuid_v4_upper().unwrap();
    let dev = StoredDevice {
        udid: udid.clone(),
        name: "Phone".into(),
        device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".into(),
        runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".into(),
        created_at_epoch_s: 1,
        last_booted_at: None,
    };
    save_device_set(
        &paths,
        &DeviceSet {
            devices: vec![dev],
            ..DeviceSet::default()
        },
    )
    .unwrap();
    let ctx = SimctlContext {
        paths,
        engine: ContainerEngine::Docker,
        env_vars: BTreeMap::new(),
        stdin_bytes: None,
    };
    (ctx, udid)
}

#[test]
fn offline_install_uses_discovered_runtime_and_copies_prepared_ipa() {
    let fixture = Fixture::new();
    let cpu = match target_arch(None) {
        TargetArch::Arm64 => X86,
        TargetArch::X86_64 => ARM,
    };
    fixture.app(&macho(cpu, 2, true), "iPhoneOS");
    let archive = fixture.archive("ipa", "");
    let (ctx, udid) = offline_device(&fixture, cpu);
    let data = device_layout(&ctx.paths, &udid).data_dir;
    let cmd = parse_simctl_args(&["install".into(), udid, archive.display().to_string()]).unwrap();
    let result = execute_simctl(&cmd, &ctx);
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert_eq!(result.stdout, "");
    let scratch_parent = ctx.paths.state_dir.join("tmp");
    assert!(fs::read_dir(&scratch_parent).unwrap().next().is_none());
    let mut containers = fs::read_dir(data.join("Containers/Bundle/Application")).unwrap();
    let app = containers
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("Sample.app");
    assert!(containers.next().is_none());
    verify_plist(&app);
    verify_signature(&fs::read(app.join("Sample")).unwrap(), cpu);

    // The guest may mutate the pending copy during registration.
    let pending = data
        .join(xsim_simctl::session::PENDING_OFFLINE_INSTALLS_REL)
        .join("dev.test.Sample/Sample.app/Sample");
    assert_eq!(
        fs::read(&pending).unwrap(),
        fs::read(app.join("Sample")).unwrap()
    );
    fs::write(pending, b"guest change").unwrap();
    verify_signature(&fs::read(app.join("Sample")).unwrap(), cpu);

    // A refusal must leave the previous installation intact and stdout clean.
    let mut encrypted = macho(cpu, 2, true);
    write32(&mut encrypted, CRYPT + 16, 1);
    fixture.app(&encrypted, "iPhoneOS");
    fixture.archive("ipa", "");
    let result = execute_simctl(&cmd, &ctx);
    assert_eq!(result.exit_code, 42);
    assert_eq!(result.stdout, "");
    assert!(result.stderr.contains("FairPlay"));
    assert!(fs::read_dir(scratch_parent).unwrap().next().is_none());
    verify_signature(&fs::read(app.join("Sample")).unwrap(), cpu);
}

fn serve_archive(body: Vec<u8>, headers: &'static str) -> (PathBuf, std::thread::JoinHandle<()>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/app.ipa?ticket=private",
        listener.local_addr().unwrap()
    );
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let reader = BufReader::new(&stream);
        for line in reader.lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(stream, "HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n").unwrap();
        stream.write_all(&body).unwrap();
    });
    (url.into(), handle)
}

#[test]
fn remote_install_runs_the_same_archive_and_fairplay_checks() {
    let fixture = Fixture::new();
    let (ctx, udid) = offline_device(&fixture, X86);
    for (entry, encrypted, error) in [
        ("", false, ""),
        ("../escape", false, "unsafe archive"),
        ("", true, "FairPlay"),
    ] {
        let mut image = macho(X86, 2, false);
        write32(&mut image, CRYPT + 16, u32::from(encrypted));
        fixture.app(&image, "iPhoneOS");
        let (url, server) =
            serve_archive(fs::read(fixture.archive("ipa", entry)).unwrap(), "200 OK");
        let cmd = parse_simctl_args(&["install".into(), udid.clone(), url.display().to_string()])
            .unwrap();
        let result = execute_simctl(&cmd, &ctx);
        server.join().unwrap();
        assert_eq!(
            result.exit_code,
            i32::from(!error.is_empty()),
            "{}",
            result.stderr
        );
        assert!(result.stderr.contains(error), "{}", result.stderr);
        assert!(!result.stderr.contains("ticket"));
        assert!(
            fs::read_dir(ctx.paths.state_dir.join("tmp"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}

#[test]
fn remote_install_rejects_unsafe_redirects_truncation_and_oversize() {
    let fixture = Fixture::new();
    for headers in [
        "302 Found\r\nLocation: http://192.0.2.1/file.ipa",
        "302 Found\r\nLocation: file:///private",
        "200 OK\r\nContent-Length: 9999999999",
        "200 OK\r\nContent-Length: 100",
        "404 Not Found",
    ] {
        let (url, server) = serve_archive(vec![], headers);
        let err = prepare_install_app(&url, TargetArch::X86_64, &fixture.0)
            .unwrap_err()
            .to_string();
        server.join().unwrap();
        assert!(err.contains("download") && !err.contains("ticket"), "{err}");
        assert!(fs::read_dir(&fixture.0).unwrap().next().is_none());
    }
    for url in [
        "http://192.0.2.1/file.ipa",
        "http://127.0.0.1@192.0.2.1/file.ipa",
        "http://localhost.example/file.ipa",
    ] {
        let err = prepare_install_app(Path::new(url), TargetArch::X86_64, &fixture.0).unwrap_err();
        assert!(err.to_string().contains("loopback"), "{err}");
    }
}

#[test]
fn addfile_uses_registered_local_storage_and_rejects_symlinks() {
    let fixture = Fixture::new();
    let (ctx, udid) = offline_device(&fixture, X86);
    let data = device_layout(&ctx.paths, &udid).data_dir;
    let group = data.join("Containers/Shared/AppGroup/ID");
    let documents = group.join("File Provider Storage");
    let source = fixture.0.join("notes.txt");
    let other = fixture.0.join("more.txt");
    fs::write(&source, "first").unwrap();
    fs::write(&other, "second").unwrap();
    let push = |paths: &[&Path]| {
        let mut args = vec!["io".to_owned(), "addfile".to_owned(), udid.clone()];
        args.extend(paths.iter().map(|p| p.display().to_string()));
        execute_simctl(&parse_simctl_args(&args).unwrap(), &ctx)
    };
    fs::create_dir_all(&group).unwrap();
    assert_eq!(push(&[&source]).exit_code, 1);
    let meta = group.join(".com.apple.mobile_container_manager.metadata.plist");
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "MCMMetadataIdentifier".into(),
        "group.com.apple.FileProvider.LocalStorage".into(),
    );
    Value::Dictionary(dict).to_file_binary(&meta).unwrap();
    let outside = fixture.0.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &documents).unwrap();
    assert_eq!(push(&[&source]).exit_code, 1);
    assert!(!outside.join("notes.txt").exists());
    fs::remove_file(&documents).unwrap();
    let result = push(&[&source, &other]);
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert_eq!(fs::read(documents.join("notes.txt")).unwrap(), b"first");
    assert_eq!(fs::read(documents.join("more.txt")).unwrap(), b"second");
    fs::write(&source, "changed").unwrap();
    assert_eq!(push(&[&source]).exit_code, 1);
    assert_eq!(fs::read(documents.join("notes.txt")).unwrap(), b"first");
    let link = fixture.0.join("link");
    symlink(&source, &link).unwrap();
    assert_eq!(push(&[&link]).exit_code, 1);
    assert_eq!(push(&[&outside]).exit_code, 1);
    fs::remove_file(documents.join("notes.txt")).unwrap();
    symlink(&other, documents.join("notes.txt")).unwrap();
    assert_eq!(push(&[&source]).exit_code, 1);
    assert_eq!(fs::read(&other).unwrap(), b"second");
    fs::rename(&group, outside.join("fake")).unwrap();
    symlink(outside.join("fake"), &group).unwrap();
    assert_eq!(push(&[&source]).exit_code, 1);
    assert!(parse_simctl_args(&["io".into(), "addfile".into(), udid]).is_err());
}

#[test]
fn ambiguous_transfer_length_leaves_no_download() {
    let fixture = Fixture::new();
    let (url, server) = serve_archive(
        b"0\r\n\r\n".to_vec(),
        "200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked",
    );
    let err = prepare_install_app(&url, TargetArch::X86_64, &fixture.0).unwrap_err();
    server.join().unwrap();
    assert!(err.to_string().contains("download"));
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
}

#[test]
fn rejects_truncated_gzip_trailer_and_cleans_scratch() {
    let fixture = Fixture::new();
    fixture.app(&macho(X86, 7, false), "iPhoneSimulator");
    let archive = fixture.archive("tgz", "");
    let file = fs::OpenOptions::new().write(true).open(&archive).unwrap();
    file.set_len(file.metadata().unwrap().len() - 4).unwrap();
    let scratch = fixture.0.join("scratch");
    assert!(prepare_install_app(&archive, TargetArch::X86_64, &scratch).is_err());
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
}

#[test]
fn relative_redirects_stop_after_three_hops() {
    use std::io::{BufRead, BufReader, Write};
    let fixture = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/one", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: /next\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });
    let err = prepare_install_app(Path::new(&url), TargetArch::X86_64, &fixture.0).unwrap_err();
    assert!(err.to_string().contains("redirect limit"), "{err}");
    server.join().unwrap();
    assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 0);
}
