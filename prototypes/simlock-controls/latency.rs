// Release-mode probe using the gateway's actual input, video and packet code on a synthetic display.
use std::{io::{self,Write},sync::{Mutex,atomic::{AtomicBool,Ordering},mpsc},time::{Instant,Duration},path::Path,thread};
mod lease{
    use super::*;
    #[derive(Default)]
    pub struct Lease{pub menu:Mutex<controls::Menu>,pub stop:AtomicBool}
    impl Lease {pub fn active(&self,_:Instant)->bool{!self.stop.load(Ordering::Relaxed)}}
}
struct Output(mpsc::Sender<Instant>);
impl Write for Output {
    fn write(&mut self,b:&[u8])->io::Result<usize>{
        if !b.starts_with(b"HTTP/") && b.len()>5 {self.0.send(Instant::now()).map_err(io::Error::other)?;}
        Ok(b.len())
    }
    fn flush(&mut self)->io::Result<()>{Ok(())}
}
fn main()->io::Result<()> {
    let lease=lease::Lease::default();
    let mut finger=controls::Finger::default();
    let mut screen=vec![130];
    screen.extend(br#"{"width":1170,"height":2532,"orientation":"portrait"}"#);
    controls::menu(&lease).update(&screen);
    let (tx,rx)=mpsc::channel();
    let mut out=Output(tx);
    let result=thread::scope(|s|->io::Result<()>{
        let task=s.spawn(||native::stream(Path::new("moving.ring"),Path::new("."),&lease,&mut out));
        let wait=||rx.recv_timeout(Duration::from_secs(6)).map_err(io::Error::other);
        let run=(||->io::Result<()>{
            wait()?;
            let mut samples=std::collections::BTreeMap::new();
            use std::os::unix::fs::FileExt;
            let file=std::fs::OpenOptions::new().write(true).open("moving.ring")?;
            let mut tap=|x:f64,y:f64|->io::Result<f64>{
                let started=Instant::now();
                for phase in ["begin","end"]{
                    let mut data=vec![3];
                    data.extend(serde_json::json!({"type":phase,"x":x/360.,"y":y/779.08}).to_string().bytes());
                    assert!(finger.route(&mut controls::menu(&lease),&data).is_none());
                }
                Ok(wait()?.duration_since(started).as_secs_f64()*1000.)
            };
            for i in 0..44u32 {
                thread::sleep(Duration::from_millis(31+u64::from(i*17%37)));
                let mut update=Vec::from(u64::from(i+2).to_le_bytes());
                update.extend(((i+1)%3).to_le_bytes());
                let started=Instant::now();
                file.write_all_at(&update,24)?;
                let elapsed=wait()?.duration_since(started).as_secs_f64()*1000.;
                if i>=4 {samples.entry("app frame").or_insert_with(Vec::new).push(elapsed);}
            }
            for i in 0..44 {
                for (name,x,y) in [("open",254.,23.),("tools",247.,256.),("back",247.,256.),("close",302.,256.)]{
                    thread::sleep(Duration::from_millis(34+(i*13)%29));
                    let elapsed=tap(x,y)?;
                    if i>=4 {samples.entry(name).or_insert_with(Vec::new).push(elapsed);}
                }
            }
            tap(254.,23.)?;tap(247.,256.)?;tap(84.,322.)?;
            for i in 0..44{
                thread::sleep(Duration::from_millis(47));
                let elapsed=tap(50.,407.)?;
                if i>=4 {samples.entry("keyboard").or_insert_with(Vec::new).push(elapsed);}
            }
            for (name,mut values) in samples{
                values.sort_by(f64::total_cmp);
                println!("{name}: n={} median={:.2}ms p95={:.2}ms",values.len(),values[20],values[37]);
            }
            Ok(())
        })();
        lease.stop.store(true,Ordering::Relaxed);
        if !task.join().map_err(|_|io::Error::other("stream thread"))??{return Err(io::Error::other("encoder inactive"))}
        run
    });
    result
}
