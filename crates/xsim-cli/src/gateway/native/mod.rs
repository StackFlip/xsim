//! Compose the controls on the viewer's private copy of an xsim frame.
mod art;
use super::controls::{Drawing, Menu, Viewer};
pub(super) use art::font;

#[cfg(test)]
mod tests {
    #[test]
    fn cached_artwork_excludes_editor_text_and_permission_targets() {
        let mut cache = Cache::default();
        let m = metadata_for_test();
        let mut d = Menu::default().draw();
        d.opened = true;
        d.tools.change("url");
        let initial = key(&m, &d);
        assert!(initial.is_some());
        d.tools.value = "private".to_owned();
        assert!(key(&m, &d).is_none());
        d.tools.value.clear();
        d.tools.shift = true;
        assert_ne!(initial, key(&m, &d));
        d.tools.notice = "Error".to_owned();
        assert!(key(&m, &d).is_none());
        d.tools.change("decision");
        assert!(key(&m, &d).is_none());
        let patch = Arc::new(Patch::new(0, 0, 1, vec![0, 0, 0, 255], false));
        for turn in 0..4 {
            d.turn = turn;
            for page in ["size", "more", "tools", "contrast"] {
                d.tools.change(page);
                cache.store(key(&m, &d), Arc::clone(&patch));
            }
        }
        assert_eq!(cache.layers.len(), 8);
    }
    pub(super) fn metadata_for_test() -> ShmSlotMeta {
        ShmSlotMeta {
            width: 1170,
            height: 2532,
            bytes_per_row: 4864,
            pixel_format: XSIM_FRAME_BGRA,
            shm_path: "test".into(),
            shm_gen: 1,
            seq: 1,
            offset: 64,
            payload_len: 12_315_648,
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

use std::{
    fs::File,
    io::{self, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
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
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
        }
        let solid = rgba
            .chunks_exact(width * 4)
            .map(|row| {
                let is_opaque = |p: &[u8; 4]| p.last() == Some(&255);
                let start = row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take_while(|p| !is_opaque(p))
                    .count();
                let end = start
                    + row
                        .as_chunks::<4>()
                        .0
                        .iter()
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
        for (pixel, source) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0.iter())
        {
            let ([r, g, b, _], [sr, sg, sb, a]) = (pixel, source);
            if *a == 0 {
                continue;
            }
            let mix = |dst: u8, src: u8| {
                let mixed = u16::from(src) * u16::from(*a) + u16::from(dst) * u16::from(255 - *a);
                u8::try_from((mixed + 127) / 255).unwrap_or_default()
            };
            *r = mix(*r, *sr);
            *g = mix(*g, *sg);
            *b = mix(*b, *sb);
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
#[derive(Debug, PartialEq, Eq, Clone)]
struct Key {
    w: u32,
    h: u32,
    format: u32,
    turn: u8,
    page: &'static str,
    shift: bool,
    symbols: bool,
}
fn key(m: &ShmSlotMeta, d: &Drawing) -> Option<Key> {
    let t = &d.tools;
    (d.opened && t.value.is_empty() && t.notice.is_empty() && t.page != "decision").then_some(Key {
        w: m.width,
        h: m.height,
        format: m.pixel_format,
        turn: d.turn,
        page: t.page,
        shift: t.shift,
        symbols: t.symbols,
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
    fn layer(&mut self, m: &ShmSlotMeta, d: &Drawing) -> io::Result<Arc<Patch>> {
        let k = key(m, d);
        if let Some(p) = self.get(k.clone()) {
            return Ok(p);
        }
        let p = Arc::new(art::render(
            m,
            d,
            Some(font().map_err(io::Error::other)?),
            false,
        )?);
        self.store(k, Arc::clone(&p));
        Ok(p)
    }
}

fn warm(m: ShmSlotMeta, turn: u8) -> mpsc::Receiver<(Key, Arc<Patch>)> {
    let (tx, rx) = mpsc::channel();
    // Bounded, public artwork only. Stop if the viewer disconnects.
    let _worker = std::thread::Builder::new()
        .name("gateway-art".into())
        .spawn(move || {
            let Ok(face) = font() else { return };
            let mut d = Menu::default().draw();
            d.opened = true;
            d.turn = turn;
            for page in ["", "tools", "more", "url"] {
                d.tools.change(page);
                let Some(k) = key(&m, &d) else { break };
                let Ok(p) = art::render(&m, &d, Some(face), false) else {
                    break;
                };
                if tx.send((k, Arc::new(p))).is_err() {
                    break;
                }
            }
        });
    rx
}
#[derive(Default)]
struct Layers {
    cache: Cache,
    base: Option<Arc<Patch>>,
    field: Option<Patch>,
    version: Option<u64>,
}
impl Layers {
    fn update(&mut self, lease: &Lease, m: &ShmSlotMeta, version: u64) -> io::Result<()> {
        if self.version == Some(version) {
            return Ok(());
        }
        let mut d = menu(lease).draw();
        self.field = if d.opened && d.tools.editing() && !d.tools.value.is_empty() {
            let strip = art::render(m, &d, Some(font().map_err(io::Error::other)?), true)?;
            d.tools.value.clear();
            Some(strip)
        } else {
            None
        };
        self.base = Some(self.cache.layer(m, &d)?);
        self.version = Some(version);
        Ok(())
    }
    fn paint(&self, dst: &mut [u8], stride: usize) {
        if let Some(p) = &self.base {
            p.paint(dst, stride);
        }
        if let Some(p) = &self.field {
            p.paint(dst, stride);
        }
    }
}

struct Video {
    reader: ShmFrameReader,
    encoder: H264StreamEncoder,
    packager: Packager,
    layers: Layers,
    retries: u8,
}
impl Video {
    fn new() -> Self {
        Self {
            reader: ShmFrameReader::new(),
            encoder: H264StreamEncoder::with_preference_and_fps(CodecPreference::Auto, 60),
            packager: Packager::default(),
            layers: Layers::default(),
            retries: 0,
        }
    }

    fn encode(
        &mut self,
        lease: &Lease,
        m: &ShmSlotMeta,
        version: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        self.layers.update(lease, m, version)?;
        if menu(lease).version() != version {
            return Ok(None);
        }
        let stride = usize::try_from(m.bytes_per_row).map_err(io::Error::other)?;
        let Some(view) = self
            .reader
            .painted_slot(m, |dst| self.layers.paint(dst, stride))
        else {
            return Ok(None);
        };
        let unit = self
            .encoder
            .encode_frame_with_idr_view(view, self.retries > 0)
            .map_err(io::Error::other)?;
        let packet = self.packager.packets(&unit)?;
        if packet.is_empty() {
            self.retries += 1;
            if self.retries > 5 {
                return Err(invalid_video());
            }
            return Ok(None);
        }
        self.retries = 0;
        Ok(Some(packet))
    }
}

fn invalid_video() -> io::Error {
    io::Error::other("no usable video frame")
}

pub(super) fn stream(path: &Path, lease: &Lease, viewer: &mut dyn Write) -> io::Result<bool> {
    let Ok(file) = File::open(path) else {
        return Ok(false);
    };
    let Some(first) = latest(&file, path) else {
        return Ok(false);
    };
    let generation = file.metadata()?.ino();
    let geometry = (first.width, first.height, first.pixel_format);
    let warm_layers = warm(first, menu(lease).draw().turn);
    let mut video = Video::new();
    let mut visible = None;
    let mut sent = None;
    let mut last = Instant::now();
    let mut checked = last;
    let mut deadline = last;
    while lease.active(Instant::now()) {
        if checked.elapsed() >= Duration::from_millis(500) {
            if path.metadata()?.ino() != generation {
                return Ok(sent.is_some());
            }
            checked = Instant::now();
        }
        if !keep_alive(viewer, &mut last, sent.is_some())? {
            return Ok(false);
        }
        wait_for_frame(lease, sent, deadline);
        for (key, layer) in warm_layers.try_iter() {
            video.layers.cache.store(Some(key), layer);
        }
        let now = Instant::now();
        deadline = now
            + Duration::from_millis(if last.elapsed() < Duration::from_millis(250) {
                2
            } else {
                6
            });
        let Some(m) = latest(&file, path) else {
            continue;
        };
        if (m.width, m.height, m.pixel_format) != geometry {
            return Ok(sent.is_some());
        }
        let version = menu(lease).version();
        if sent == Some((m.seq, version)) {
            continue;
        }
        let packet = match video.encode(lease, &m, version) {
            Ok(Some(packet)) => packet,
            Ok(None) => continue,
            Err(_) if sent.is_none() => return Ok(false),
            Err(e) => return Err(e),
        };
        if !lease.active(Instant::now()) {
            break;
        }
        if visible.is_none() {
            viewer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        }
        viewer.write_all(&packet)?;
        viewer.flush()?;
        if sent.is_none() {
            visible = Some(Viewer::start(lease));
        }
        sent = Some((m.seq, version));
        last = Instant::now();
        deadline = now + Duration::from_micros(16_667);
    }
    Ok(true)
}

#[cfg(test)]
mod rendering_tests {
    use super::*;

    #[test]
    fn launcher_and_drag_do_not_cover_the_display() {
        let m = tests::metadata_for_test();
        let mut d = Menu::default().draw();
        let p = art::render(&m, &d, None, false).unwrap();
        assert_eq!(p.width, 49);
        assert!(p.y < 75 && p.x > 760);
        assert_eq!(p.rgba[3], 0);
        assert!(p.rgba.as_chunks::<4>().0.iter().any(|c| c[3] == 255));
        d.drag = true;
        let drag = art::render(&m, &d, None, false).unwrap();
        assert!(drag.width > p.width);
    }

    #[test]
    fn panels_and_text_follow_all_four_rotations() {
        let mut m = tests::metadata_for_test();
        m.width = 360;
        m.height = 780;
        let mut d = Menu::default().draw();
        d.opened = true;
        d.tools.change("url");
        d.tools.value = "a".repeat(1024);
        for (turn, (x, y, w, h)) in [
            (40, 290, 280, 34),
            (80, 250, 34, 280),
            (40, 456, 280, 34),
            (246, 250, 34, 280),
        ]
        .into_iter()
        .enumerate()
        {
            d.turn = u8::try_from(turn).unwrap();
            let panel = art::render(&m, &d, None, false).unwrap();
            assert_eq!((panel.x, panel.y, panel.width), (24, 234, 312));
            let field = art::render(&m, &d, None, true).unwrap();
            assert_eq!(
                (field.x, field.y, field.width, field.rgba.len()),
                (x, y, w, w * h * 4)
            );
        }
    }
}

fn keep_alive(viewer: &mut dyn Write, last: &mut Instant, started: bool) -> io::Result<bool> {
    if last.elapsed() >= Duration::from_secs(5) {
        if !started {
            return Ok(false);
        }
        viewer.write_all(&[0, 0, 0, 1, 0])?;
        viewer.flush()?;
        *last = Instant::now();
    }
    Ok(true)
}

fn wait_for_frame(lease: &Lease, sent: Option<(u64, u64)>, deadline: Instant) {
    if let Some((_, version)) = sent {
        super::controls::wait_for_redraw(
            lease,
            version,
            deadline.saturating_duration_since(Instant::now()),
        );
    }
}
