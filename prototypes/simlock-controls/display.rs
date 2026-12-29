// Release-mode probe using the gateway's actual input, video and packet code on a synthetic display.
use std::{io::{self,Write},sync::{Mutex,atomic::{AtomicBool,Ordering},mpsc},time::{Instant,Duration},path::Path,thread};
mod lease{
    use super::*;
    #[derive(Default)]
    pub struct Lease{pub menu:Mutex<controls::Menu>,pub stop:AtomicBool}
    impl Lease {pub fn active(&self,_:Instant)->bool{!self.stop.load(Ordering::Relaxed)}}
}
use std::io::BufRead;
fn main()->io::Result<()> {
    let lease=lease::Lease::default();
    let mut finger=controls::Finger::default();
    let mut screen=vec![130];
    screen.extend(br#"{"width":1170,"height":2532,"orientation":"portrait"}"#);
    controls::menu(&lease).update(&screen);
    thread::scope(|s|->io::Result<()>{
        let task=s.spawn(||native::stream(Path::new("moving.ring"),Path::new("."),&lease,&mut io::stdout().lock()));
        for msg in io::stdin().lock().split(b'\n'){
            let data=msg?;
            if data.first()!=Some(&3) || finger.route(&mut controls::menu(&lease),&data).is_some(){
                eprintln!("unexpected input");
            }
        }
        lease.stop.store(true,Ordering::Relaxed);
        if !task.join().map_err(|_|io::Error::other("stream thread"))??{return Err(io::Error::other("encoder inactive"))}
        Ok(())
    })
}
