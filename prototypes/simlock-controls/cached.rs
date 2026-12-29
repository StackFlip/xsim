use std::sync::{Arc,mpsc};
use std::collections::VecDeque;

struct Patch {
    x: usize,
    y: usize,
    width: usize,
    rgba:Vec<u8>,
    solid:Vec<std::ops::Range<usize>>,
}
impl Patch {
    fn new(x:usize,y:usize,width:usize,mut rgba:Vec<u8>,bgra:bool)->Self{
        if bgra {
            for p in rgba.chunks_exact_mut(4){ p.swap(0,2); }
        }
        let solid=rgba.chunks_exact(width*4).map(|row|{
            let is_opaque=|p:&[u8]|p.last()==Some(&255);
            let start=row.chunks_exact(4).take_while(|p|!is_opaque(p)).count();
            let end=start+row.chunks_exact(4).skip(start).take_while(|p|is_opaque(p)).count();
            start*4..end*4
        }).collect();
        Self{x,y,width,rgba,solid}
    }
    fn edge(dst:&mut[u8],src:&[u8]){
        for (p,s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)){
            if let ([r,g,b,_],[sr,sg,sb,a])=(p,s) {
                if *a==0{continue}
                let mix=|dst:u8,src:u8|{
                    let n=u16::from(src)*u16::from(*a)+u16::from(dst)*u16::from(255-*a);
                    u8::try_from((n+127)/255).unwrap_or_default()
                };
                *r=mix(*r,*sr);*g=mix(*g,*sg);*b=mix(*b,*sb);
            }
        }
    }
    fn paint(&self,dst:&mut[u8],stride:usize){
        let begin=self.x*4;
        let bytes=self.width*4;
        for ((row,src),solid) in dst.chunks_exact_mut(stride).skip(self.y).zip(self.rgba.chunks_exact(bytes)).zip(&self.solid){
            let Some(region)=row.get_mut(begin..begin+bytes) else {continue};
            let (left,rest)=region.split_at_mut(solid.start);
            let (mid,right)=rest.split_at_mut(solid.len());
            let (sl,sr)=src.split_at(solid.start);
            let (sm,se)=sr.split_at(solid.len());
            Self::edge(left,sl);
            mid.copy_from_slice(sm);
            Self::edge(right,se);
        }
    }
}

// Only static pages can be reused. An editor's text and permission target never enter this cache.
#[derive(PartialEq,Eq,Clone)]
struct Key{ w:u32,h:u32,format:u32,turn:u64,page:String }
fn key(m:&ShmSlotMeta,draw:&Value)->Option<Key>{
    let tools=draw.get("tools")?;
    let page=tools.get("page")?.as_str()?;
    if !draw.get("opened")?.as_bool()?||tools.get("editing")?.as_bool()?||
        !tools.get("text")?.as_str()?.is_empty()||!tools.get("notice")?.as_str()?.is_empty()||
        !matches!(page,""|"tools"|"more"|"contrast"|"permission"|"biometric"|"size"|"confirm"){return None}
    Some(Key{w:m.width,h:m.height,format:m.pixel_format,turn:draw.get("turn")?.as_u64()?,page:page.into()})
}
#[derive(Default)]
struct Cache{layers:VecDeque<(Key,Arc<Patch>)>}
impl Cache {
    fn store(&mut self,k:Option<Key>,p:Arc<Patch>){
        if let Some(k)=k{
            self.layers.retain(|(old,_)|*old!=k);
            self.layers.push_front((k,p));
            let mut bytes=0;
            self.layers.truncate(8);
            self.layers.retain(|(_,v)|{bytes+=v.rgba.len();bytes<=40*1024*1024});
        }
    }
    fn get(&self,k:Option<Key>)->Option<Arc<Patch>>{
        let k=k?;
        self.layers.iter().find(|(other,_)|*other==k).map(|(_,p)|Arc::clone(p))
    }
    fn layer(&mut self,painter:&mut Painter,m:&ShmSlotMeta,draw:Value)->io::Result<Arc<Patch>>{
        let k=key(m,&draw);
        if let Some(p)=self.get(k.clone()){return Ok(p)}
        let p=Arc::new(painter.patch(m,draw)?);
        self.store(k,Arc::clone(&p));
        Ok(p)
    }
}

// Prepare common artwork independently of the video thread. The worker sees no user input.
fn warm(root:&Path,m:ShmSlotMeta,turn:u64)->mpsc::Receiver<(Key,Arc<Patch>)>{
    let (tx,rx)=mpsc::channel();
    let root=root.to_owned();
    let _worker=std::thread::spawn(move||{
        let Ok(mut painter)=Painter::new(&root) else{return};
        for name in ["","tools","more"]{
            let mut t=super::toolbox::Tools::default();
            t.change(name);
            let draw=json!({"opened":true,"turn":turn,"tools":t.drawing()});
            let Some(k)=key(&m,&draw) else{break};
            let Ok(layer)=painter.patch(&m,draw) else{break};
            if tx.send((k,Arc::new(layer))).is_err(){break}
        }
    });
    rx
}
