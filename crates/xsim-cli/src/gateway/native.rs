#[cfg(test)]
mod tests {
    #[test]
    fn only_empty_editor_chrome_can_be_cached() {
        let m = metadata_for_test();
        let mut form = json!({"turn":1,"opened":true,"tools":{"editing":true,"page":"url","text":"private","notice":"","rows":["abcdef"]}});
        assert!(key(&m, &form).is_none());
        let field = split_editor(&mut form).expect("expected input strip");
        assert_eq!(field["input"], "private");
        assert!(!form.to_string().contains("private"));
        let a = key(&m, &form).expect("empty keyboard");
        form["tools"]["rows"] = json!(["ABCDEF"]);
        assert!(Some(a) != key(&m, &form));
        form["tools"]["notice"] = json!("failure");
        assert!(key(&m, &form).is_none());
    }
    #[test]
    fn cache_is_bounded_and_never_reuses_private_input() {
        let mut cache = Cache::default();
        let m = metadata_for_test();
        let public = json!({"opened":true,"turn":0,"tools":{"page":"tools","text":"","notice":"","editing":false}});
        let private = json!({"opened":true,"turn":0,"tools":{"page":"url","text":"private","notice":"","editing":true}});
        assert!(key(&m, &private).is_none());
        let patch = Arc::new(Patch::new(0, 0, 1, vec![0, 0, 0, 255], false));
        cache.store(key(&m, &public), Arc::clone(&patch));
        assert!(cache.get(key(&m, &public)).is_some());
        for turn in 0..4 {
            for page in ["size", "more", "tools", "contrast"] {
                let mut other = public.clone();
                other["turn"] = json!(turn);
                other["tools"]["page"] = json!(page);
                cache.store(key(&m, &other), Arc::clone(&patch));
            }
        }
        assert!(cache.layers.len() <= 8);
        assert!(cache.get(None).is_none());
    }
    fn metadata_for_test() -> ShmSlotMeta {
        ShmSlotMeta {
            width: 1170,
            height: 2532,
            bytes_per_row: 4864,
            pixel_format: XSIM_FRAME_BGRA,
            shm_path: "test".into(),
            shm_gen: 1,
            seq: 1,
            offset: 64,
            payload_len: 12315648,
            received_at: Instant::now(),
        }
    }
    #[test]
    fn spans_keep_round_corners_and_mixed_alpha() {
        let mut pixels = vec![80; 4 * 4 * 4];
        let p = Patch::new(
            1,
            1,
            2,
            vec![
                0, 0, 0, 0, 100, 200, 150, 255, 120, 40, 80, 127, 0, 60, 200, 255,
            ],
            false,
        );
        p.paint(&mut pixels, 16);
        assert_eq!(&pixels[20..28], &[80, 80, 80, 80, 100, 200, 150, 255]);
        assert_eq!(&pixels[36..44], &[100, 60, 80, 80, 0, 60, 200, 255]);
    }
    use super::*;
    #[test]
    fn private_blend_keeps_padding_and_alpha() {
        let mut data = vec![20, 40, 50, 255, 7, 7, 7, 7, 10, 10, 10, 255, 6, 6, 6, 6];
        let patch = Patch::new(0, 0, 1, vec![100, 20, 200, 255, 255, 0, 0, 0], true);
        patch.paint(&mut data, 8);
        assert_eq!(
            data,
            [200, 20, 100, 255, 7, 7, 7, 7, 10, 10, 10, 255, 6, 6, 6, 6]
        );
    }
    #[test]
    fn broken_header_rejected() {
        assert!(metadata(Path::new("fake"), &[0; 64]).is_none());
    }
}

use super::{controls::menu, lease::Lease, stream::Packager};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use xsim_serve::{
    codec_ffi::CodecPreference,
    encode::H264StreamEncoder,
    frame_store::{ShmFrameReader, ShmSlotMeta},
    ingest::{
        XSIM_FRAME_BGRA, XSIM_FRAME_MAX_BYTES, XSIM_FRAME_MAX_DIMENSION, XSIM_FRAME_RGBA,
        XSIM_FRAME_SHM_MAGIC, XSIM_FRAME_SHM_VERSION,
    },
};

fn metadata(path: &Path, h: &[u8; 64]) -> Option<ShmSlotMeta> {
    let u = |i: usize| Some(u32::from_le_bytes(*h.get(i..)?.first_chunk()?));
    let l = |i: usize| Some(u64::from_le_bytes(*h.get(i..)?.first_chunk()?));
    let (seq, slot, width, height, row, format, bytes) =
        (l(24)?, u(32)?, u(36)?, u(40)?, u(44)?, u(48)?, l(52)?);
    if u(0)? != XSIM_FRAME_SHM_MAGIC
        || u(4)? != XSIM_FRAME_SHM_VERSION
        || u(8)? != 64
        || u(60)? != 0
        || seq == 0
        || slot >= u(12)?
        || u(12)? < 2
        || bytes > l(16)?
        || bytes > XSIM_FRAME_MAX_BYTES
        || !matches!(format, XSIM_FRAME_BGRA | XSIM_FRAME_RGBA)
        || width.min(height) == 0
        || width.max(height) > XSIM_FRAME_MAX_DIMENSION
        || row < width.checked_mul(4)?
        || bytes != u64::from(row) * u64::from(height)
    {
        return None;
    }
    Some(ShmSlotMeta {
        shm_path: path.to_owned(),
        shm_gen: 1,
        seq,
        width,
        height,
        bytes_per_row: row,
        pixel_format: format,
        payload_len: usize::try_from(bytes).ok()?,
        offset: 64u64.checked_add(l(16)?.checked_mul(u64::from(slot))?)?,
        received_at: Instant::now(),
    })
}
fn latest(file: &File, path: &Path) -> Option<ShmSlotMeta> {
    let mut h = [0; 64];
    file.read_exact_at(&mut h, 0).ok()?;
    let m = metadata(path, &h)?;
    (m.offset.checked_add(u64::try_from(m.payload_len).ok()?)? <= file.metadata().ok()?.len())
        .then_some(m)
}

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};

struct Patch {
    x: usize,
    y: usize,
    width: usize,
    rgba: Vec<u8>,
    solid: Vec<std::ops::Range<usize>>,
}
impl Patch {
    fn new(x: usize, y: usize, width: usize, mut rgba: Vec<u8>, bgra: bool) -> Self {
        if bgra {
            for p in rgba.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
        }
        let solid = rgba
            .chunks_exact(width * 4)
            .map(|row| {
                let is_opaque = |p: &[u8]| p.last() == Some(&255);
                let start = row.chunks_exact(4).take_while(|p| !is_opaque(p)).count();
                let end = start
                    + row
                        .chunks_exact(4)
                        .skip(start)
                        .take_while(|p| is_opaque(p))
                        .count();
                start * 4..end * 4
            })
            .collect();
        Self {
            x,
            y,
            width,
            rgba,
            solid,
        }
    }
    fn edge(dst: &mut [u8], src: &[u8]) {
        for (p, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            if let ([r, g, b, _], [sr, sg, sb, a]) = (p, s) {
                if *a == 0 {
                    continue;
                }
                let mix = |dst: u8, src: u8| {
                    let n = u16::from(src) * u16::from(*a) + u16::from(dst) * u16::from(255 - *a);
                    u8::try_from((n + 127) / 255).unwrap_or_default()
                };
                *r = mix(*r, *sr);
                *g = mix(*g, *sg);
                *b = mix(*b, *sb);
            }
        }
    }
    fn paint(&self, dst: &mut [u8], stride: usize) {
        let begin = self.x * 4;
        let bytes = self.width * 4;
        for ((row, src), solid) in dst
            .chunks_exact_mut(stride)
            .skip(self.y)
            .zip(self.rgba.chunks_exact(bytes))
            .zip(&self.solid)
        {
            let Some(region) = row.get_mut(begin..begin + bytes) else {
                continue;
            };
            let (left, rest) = region.split_at_mut(solid.start);
            let (mid, right) = rest.split_at_mut(solid.len());
            let (sl, sr) = src.split_at(solid.start);
            let (sm, se) = sr.split_at(solid.len());
            Self::edge(left, sl);
            mid.copy_from_slice(sm);
            Self::edge(right, se);
        }
    }
}

// Only static pages can be reused. An editor's text and permission target never enter this cache.
#[derive(PartialEq, Eq, Clone)]
struct Key {
    w: u32,
    h: u32,
    format: u32,
    turn: u64,
    page: String,
}
fn split_editor(draw: &mut Value) -> Option<Value> {
    let turn = draw.get("turn")?.as_u64()?;
    let tools = draw.get_mut("tools")?;
    if !tools.get("editing")?.as_bool()? || !tools.get("notice")?.as_str()?.is_empty() {
        return None;
    }
    let text = tools.get_mut("text")?;
    if text.as_str()?.is_empty() {
        return None;
    }
    let input = std::mem::replace(text, json!(""));
    Some(json!({"turn":turn,"input":input}))
}
fn key(m: &ShmSlotMeta, draw: &Value) -> Option<Key> {
    let tools = draw.get("tools")?;
    let page = tools.get("page")?.as_str()?;
    if !draw.get("opened")?.as_bool()?
        || !tools.get("text")?.as_str()?.is_empty()
        || !tools.get("notice")?.as_str()?.is_empty()
    {
        return None;
    }
    let id = if tools.get("editing")?.as_bool()? {
        if !matches!(page, "url" | "launch" | "location" | "clipboard" | "push") {
            return None;
        }
        format!(
            "{page}-{}-{}",
            tools.get("rows")?,
            tools
                .get("symbols")
                .and_then(Value::as_bool)
                .unwrap_or_default()
        )
    } else if matches!(
        page,
        "" | "tools" | "more" | "size" | "biometric" | "contrast" | "permission" | "confirm"
    ) {
        page.to_owned()
    } else {
        return None;
    };
    Some(Key {
        w: m.width,
        h: m.height,
        format: m.pixel_format,
        turn: draw.get("turn")?.as_u64()?,
        page: id,
    })
}
#[derive(Default)]
struct Cache {
    layers: VecDeque<(Key, Arc<Patch>)>,
}
impl Cache {
    fn store(&mut self, k: Option<Key>, p: Arc<Patch>) {
        if let Some(k) = k {
            self.layers.retain(|(old, _)| *old != k);
            self.layers.push_front((k, p));
            let mut bytes = 0;
            self.layers.truncate(8);
            self.layers.retain(|(_, v)| {
                bytes += v.rgba.len();
                bytes <= 40 * 1024 * 1024
            });
        }
    }
    fn get(&self, k: Option<Key>) -> Option<Arc<Patch>> {
        let k = k?;
        self.layers
            .iter()
            .find(|(other, _)| *other == k)
            .map(|(_, p)| Arc::clone(p))
    }
    fn layer(
        &mut self,
        painter: &mut Painter,
        m: &ShmSlotMeta,
        draw: Value,
    ) -> io::Result<Arc<Patch>> {
        let k = key(m, &draw);
        if let Some(p) = self.get(k.clone()) {
            return Ok(p);
        }
        let p = Arc::new(painter.patch(m, draw)?);
        self.store(k, Arc::clone(&p));
        Ok(p)
    }
}

// Prepare common artwork independently of the video thread. The worker sees no user input.
fn warm(root: &Path, m: ShmSlotMeta, turn: u64) -> mpsc::Receiver<(Key, Arc<Patch>)> {
    let (tx, rx) = mpsc::channel();
    let root = root.to_owned();
    let _worker = std::thread::spawn(move || {
        let Ok(mut painter) = Painter::new(&root) else {
            return;
        };
        for name in ["", "tools", "more", "url"] {
            let mut t = super::toolbox::Tools::default();
            t.change(name);
            let draw = json!({"opened":true,"turn":turn,"tools":t.drawing()});
            let Some(k) = key(&m, &draw) else { break };
            let Ok(layer) = painter.patch(&m, draw) else {
                break;
            };
            if tx.send((k, Arc::new(layer))).is_err() {
                break;
            }
        }
    });
    rx
}
struct Painter(Child);
impl Drop for Painter {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}
impl Painter {
    fn new(root: &Path) -> io::Result<Self> {
        Command::new(root.join(".venv/bin/python"))
            .arg(root.join("fast_paint.py"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map(Self)
    }
    fn patch(&mut self, m: &ShmSlotMeta, draw: Value) -> io::Result<Patch> {
        let err = || io::Error::other("invalid control layer");
        let w = m.width;
        let h = m.height;
        writeln!(
            self.0.stdin.as_mut().ok_or_else(err)?,
            "{}",
            json!([w, h, draw])
        )?;
        let out = self.0.stdout.as_mut().ok_or_else(err)?;
        let mut word = || -> io::Result<u32> {
            let mut bytes = [0; 4];
            out.read_exact(&mut bytes)?;
            Ok(u32::from_be_bytes(bytes))
        };
        let (x, y, size, rows) = (word()?, word()?, word()?, word()?);
        if size == 0
            || rows == 0
            || rows > 4096
            || size > 4096
            || x.checked_add(size).is_none_or(|n| n > w)
            || y.checked_add(rows).is_none_or(|n| n > h)
        {
            return Err(err());
        }
        let to_usize = |n| usize::try_from(n).map_err(io::Error::other);
        let mut rgba = vec![0; to_usize(size * rows * 4)?];
        out.read_exact(&mut rgba)?;
        Ok(Patch::new(
            to_usize(x)?,
            to_usize(y)?,
            to_usize(size)?,
            rgba,
            m.pixel_format == XSIM_FRAME_BGRA,
        ))
    }
}

pub(super) fn stream(
    path: &Path,
    root: &Path,
    lease: &Lease,
    viewer: &mut dyn Write,
) -> io::Result<bool> {
    let Ok(file) = File::open(path) else {
        return Ok(false);
    };
    let Some(first) = latest(&file, path) else {
        return Ok(false);
    };
    let mut cache = Cache::default();
    let turn = menu(lease)
        .draw()
        .get("turn")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let warm_layers = warm(root, first, turn);
    let generation = file.metadata()?.ino();
    let mut painter = Painter::new(root)?;
    let mut reader = ShmFrameReader::new();
    let mut encoder = H264StreamEncoder::with_preference_and_fps(CodecPreference::Auto, 60);
    let mut packager = Packager::default();
    let mut patch = None;
    let mut field = None;
    let mut sent = None;
    let mut last = Instant::now();
    let mut checked = last;
    let mut deadline = last;
    let mut tries = 0;
    while lease.active(Instant::now()) {
        if checked.elapsed() >= Duration::from_millis(500) {
            if path.metadata()?.ino() != generation {
                return Ok(sent.is_some());
            }
            checked = Instant::now();
        }
        if last.elapsed() >= Duration::from_secs(5) {
            if sent.is_none() {
                return Ok(false);
            }
            viewer.write_all(&[0, 0, 0, 1, 0])?;
            viewer.flush()?;
            last = Instant::now();
        }
        if let Some((_, version)) = sent {
            super::controls::wait_for_redraw(
                lease,
                version,
                deadline.saturating_duration_since(Instant::now()),
            );
        }
        for (key, layer) in warm_layers.try_iter() {
            cache.store(Some(key), layer);
        }
        let now = Instant::now();
        deadline = now
            + if last.elapsed() < Duration::from_millis(250) {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(6)
            };
        let Some(m) = latest(&file, path) else {
            continue;
        };
        let version = menu(lease).version();
        if sent == Some((m.seq, version)) {
            continue;
        }
        if sent.is_none_or(|(_, v)| v != version) || patch.is_none() {
            let mut draw = menu(lease).draw();
            let text = split_editor(&mut draw);
            patch = Some(cache.layer(&mut painter, &m, draw)?);
            field = text.map(|t| painter.patch(&m, t)).transpose()?;
        }
        if menu(lease).version() != version {
            continue;
        }
        let Some(m) = latest(&file, path) else {
            continue;
        };
        let stride = usize::try_from(m.bytes_per_row).map_err(io::Error::other)?;
        let Some(view) = reader.painted_slot(&m, |dst| {
            if let Some(layer) = &patch {
                layer.paint(dst, stride);
            }
            if let Some(strip) = &field {
                strip.paint(dst, stride);
            }
        }) else {
            continue;
        };
        let Ok(unit) = encoder.encode_frame_with_idr_view(view, tries > 0) else {
            return Ok(sent.is_some());
        };
        let packet = packager.packets(&unit)?;
        if packet.is_empty() {
            tries += 1;
            if tries > 5 {
                return Ok(sent.is_some());
            }
            continue;
        }
        tries = 0;
        if !lease.active(Instant::now()) {
            break;
        }
        if sent.is_none() {
            viewer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        }
        viewer.write_all(&packet)?;
        viewer.flush()?;
        sent = Some((m.seq, version));
        last = Instant::now();
        deadline = now + Duration::from_micros(16_667);
    }
    Ok(true)
}
