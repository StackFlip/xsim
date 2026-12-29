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
fn main(){
    let mut pixels=vec![50u8;1170*2532*4];
    for size in [49,1014] {
        let patch=Patch::new(75,100,size,vec![if size==49{175u8}else{255u8};size*size*4],true);
        let mut samples=Vec::new();
        for _ in 0..110{
            let frame=std::hint::black_box(&mut pixels);
            let at=std::time::Instant::now();
            std::hint::black_box(&patch).paint(frame,4680);
            samples.push(at.elapsed());
            std::hint::black_box(&pixels);
        }
        samples.drain(0..10);
        samples.sort();
        println!("{}x{} blended in {:?} median, {:?} p95",size,size,samples.get(50),samples.get(94));
    }
}
