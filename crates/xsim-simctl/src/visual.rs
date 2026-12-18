//! Offline, pixel-exact comparison of two RGBA8 screenshots.
use std::io::{self, Read};
use std::path::Path;

use rustix::fs::OFlags;
use serde::Serialize;

use crate::a11y_ocr::{BoundsPx, RgbaImage, decode_png_rgba};
use crate::execute::SimctlOutcome;
use crate::io_cmd::{open_path, publish};
use crate::parse_dev::DiffOptions;

/// Compressed input cap, in addition to the decoder's geometry and RGBA limits.
const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;

fn load(path: &Path) -> Result<RgbaImage, String> {
    let read = || -> io::Result<Vec<u8>> {
        let file = open_path(path, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
            return Err(io::Error::other("expected regular PNG within byte limit"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_INPUT_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(io::Error::other("PNG exceeds byte limit"));
        }
        Ok(bytes)
    };
    read()
        .map_err(|err| err.to_string())
        .and_then(|bytes| decode_png_rgba(&bytes))
        .map_err(|err| format!("{}: {err}", path.display()))
}

fn save(path: &Path, frame: &RgbaImage) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing output name"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = open_path(parent, OFlags::DIRECTORY | OFlags::PATH)?;
    publish(&dir, name, |file| {
        let mut encoder = png::Encoder::new(file, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&frame.pixels)?;
        writer.finish()?;
        Ok(())
    })
}

#[derive(Debug, Serialize)]
struct Report {
    total_pixels: u32,
    changed_pixels: u32,
    max_channel_delta: u8,
    diff_percent: f64,
    bounds: Option<BoundsPx>,
}

fn compare(opts: &DiffOptions) -> Result<Report, String> {
    let before = load(&opts.before)?;
    let mut after = load(&opts.after)?;
    let (width, height) = (before.width, before.height);
    if (width, height) != (after.width, after.height) {
        return Err("PNG dimensions must match".into());
    }
    let mut changed_pixels = 0;
    let mut max_channel_delta = 0;
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    let pixels = before
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(after.pixels.as_chunks_mut::<4>().0);
    for (i, (a, b)) in (0_u32..).zip(pixels) {
        if a == b {
            continue;
        }
        for (old, new) in a.iter().zip(b.iter()) {
            max_channel_delta = max_channel_delta.max(old.abs_diff(*new));
        }
        changed_pixels += 1;
        let (x, y) = (i % width, i / width);
        left = left.min(x);
        top = top.min(y);
        right = right.max(x + 1);
        bottom = bottom.max(y + 1);
        *b = [255, 0, 255, 255];
    }
    if let Some(path) = &opts.out {
        if let Ok(output) = path.canonicalize()
            && [&opts.before, &opts.after]
                .iter()
                .any(|p| p.canonicalize().is_ok_and(|input| input == output))
        {
            return Err("diff output must differ from both input paths".into());
        }
        save(path, &after).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    let total_pixels = width * height;
    Ok(Report {
        total_pixels,
        changed_pixels,
        max_channel_delta,
        diff_percent: f64::from(changed_pixels) * 100.0 / f64::from(total_pixels),
        bounds: (changed_pixels > 0).then(|| BoundsPx {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }),
    })
}

pub(crate) fn execute(opts: &DiffOptions) -> SimctlOutcome {
    let report = match compare(opts) {
        Ok(value) => value,
        Err(err) => return SimctlOutcome::err(1, format!("simctl io diff: {err}")),
    };
    let text = if opts.json {
        match serde_json::to_string(&report) {
            Ok(json) => json,
            Err(err) => return SimctlOutcome::err(1, err.to_string()),
        }
    } else {
        format!(
            "{}/{} pixels changed ({:.6}%), max channel delta {}, bounds {:?}",
            report.changed_pixels,
            report.total_pixels,
            report.diff_percent,
            report.max_channel_delta,
            report.bounds
        )
    };
    let mut outcome = SimctlOutcome::ok_text(format!("{text}\n"));
    outcome.exit_code = i32::from(report.diff_percent > opts.threshold());
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SimctlCommand, parse_simctl_args};
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_invalid_diff_arguments() {
        for tail in [
            "",
            "a",
            "a b --threshold",
            "a b --threshold -1",
            "a b --threshold NaN",
            "a b --threshold 101",
            "a b --out --json",
            "a b --out x --out y",
            "a b --json --json",
            "a b --what",
        ] {
            let args = format!("io diff {tail}")
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert!(parse_simctl_args(&args).is_err(), "{tail}");
        }
    }

    #[test]
    fn rejects_partial_and_oversized_png_frames() {
        for width in [1, 8193] {
            let mut bytes = Vec::new();
            {
                let encoder = png::Encoder::new(&mut bytes, width, 1);
                let mut writer = encoder.write_header().unwrap();
                writer
                    .write_image_data(&vec![0; usize::try_from(width).unwrap()])
                    .unwrap();
                writer.finish().unwrap();
            }
            if width == 1 {
                bytes.truncate(bytes.len() - 12);
            }
            assert!(decode_png_rgba(&bytes).is_err());
        }
    }

    fn run_diff(a: &Path, b: &Path, out: &Path, pct: &str) -> SimctlOutcome {
        let args = [
            "io",
            "diff",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--threshold",
            pct,
            "--out",
            out.to_str().unwrap(),
            "--json",
        ];
        let SimctlCommand::Diff(opts) = parse_simctl_args(&args.map(str::to_owned)).unwrap() else {
            panic!()
        };
        execute(&opts)
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn diff_reports_alpha_bounds_and_threshold_and_rejects_unsafe_output() {
        let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
        std::fs::create_dir(&root).unwrap();
        let a = root.join("a.png");
        let b = root.join("b.png");
        let out = root.join("diff.png");
        let mut frame = RgbaImage {
            width: 2,
            height: 2,
            pixels: vec![255; 16],
        };
        save(&a, &frame).unwrap();
        let run = |pct: &str| run_diff(&a, &b, &out, pct);
        assert_ne!(run_diff(&a, &a, &a, "0").stderr, "");
        save(&b, &frame).unwrap();
        let same = run("0");
        assert_eq!(same.exit_code, 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&same.stdout).unwrap()["bounds"],
            serde_json::Value::Null
        );
        frame.pixels[7] = 5;
        frame.pixels[12] = 200;
        save(&b, &frame).unwrap();
        let changed = run("49.99");
        assert_eq!(changed.exit_code, 1);
        let report: serde_json::Value = serde_json::from_str(&changed.stdout).unwrap();
        assert_eq!(
            report["bounds"],
            serde_json::json!({"x":1,"y":0,"width":1,"height":2})
        );
        assert_eq!(report["changed_pixels"], 2);
        assert_eq!(report["max_channel_delta"], 250);
        assert_eq!(report["diff_percent"], 50.0);
        assert_eq!(run("50").exit_code, 0);
        assert_eq!(&load(&out).unwrap().pixels[4..8], &[255, 0, 255, 255]);
        std::fs::remove_file(&out).unwrap();
        symlink(&a, &out).unwrap();
        assert_ne!(run("100").stderr, "");
        assert_eq!(load(&a).unwrap().pixels, vec![255; 16]);
        symlink(&root, root.join("link")).unwrap();
        assert!(save(&root.join("link/output"), &frame).is_err());
        frame.width = 1;
        frame.height = 4;
        save(&b, &frame).unwrap();
        assert!(run("100").stderr.contains("dimensions"));
        std::fs::write(&b, b"not a PNG").unwrap();
        assert!(load(&b).is_err());
        std::fs::File::create(&b)
            .unwrap()
            .set_len(MAX_INPUT_BYTES + 1)
            .unwrap();
        assert!(load(&b).unwrap_err().contains("limit"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
