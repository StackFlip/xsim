from pathlib import Path
f=Path('src/crates/xsim-cli/src/gateway/stream.rs')
s=f.read_text().replace('struct Touch {','pub(super) struct Touch {').replace('    phase: Phase,','    pub(super) phase: Phase,').replace('    x: f64,','    pub(super) x: f64,').replace('    y: f64,','    pub(super) y: f64,').replace('enum Phase {','pub(super) enum Phase {')
s=s.replace('use super::lease::Lease;', 'use super::lease::Lease;\nuse super::controls::{menu, Finger};')
s=s.replace('    let mut checked = Instant::now();','    let mut checked = Instant::now();\n    let mut finger = Finger::default();\n    menu(lease).update(screen);').replace('if let Some(action) = action(&payload) {','if let Some(packet) = finger.route(&mut menu(lease), &payload)\n                && let Some(action) = action(&packet) {').replace('*screen = now;', '*screen = now;\n                menu(lease).update(screen);')
s=s.replace('source.get_ref().set_read_timeout(Some(TICK))?;', '''if let Some(root) = std::env::var_os("XSIM_CONTROLS_TRIAL") {
        let screen = screen_packet(host,&lease.simulator.udid).map_err(io::Error::other)?;
        menu(lease).update(&screen);
        source.get_ref().set_read_timeout(Some(Duration::from_millis(32)))?;
        return filtered(lease,viewer,source,std::path::Path::new(&root));
    }
    source.get_ref().set_read_timeout(Some(TICK))?;
    feed(lease,viewer,source,false)
}

fn filtered(lease:&Lease,viewer:&mut dyn Write, source:BufReader<std::os::unix::net::UnixStream>,root:&std::path::Path) -> io::Result<()> {
    use std::process::{Command,Stdio};
    let mut child=Command::new(root.join(".venv/bin/python"))
        .arg(root.join("filter.py")).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut input=child.stdin.take().ok_or_else(||invalid("no filter input"))?;
    let mut output=child.stdout.take().ok_or_else(||invalid("no filter output"))?;
    std::thread::scope(|scope|{
        let pump=scope.spawn(move ||feed(lease,&mut input,source,true));
        let result=io::copy(&mut output,viewer);
        drop(child.kill());
        drop(child.wait());
        result?;
        pump.join().map_err(|_|invalid("video reader stopped"))?
    })
}

fn feed(lease:&Lease,viewer:&mut dyn Write,mut source:BufReader<std::os::unix::net::UnixStream>,trial:bool) -> io::Result<()> {
    let mut last=None;''')
s=s.replace('        match source.read(&mut chunk) {','''        if trial {
            let state=menu(lease).state();
            if last!=Some(state) {
                let mut packet=Vec::new();
                push_packet(&mut packet,4,&[u8::from(state.0),state.1])?;
                viewer.write_all(&packet)?;
                last=Some(state);
            }
        }
        match source.read(&mut chunk) {''')
s=s.replace('let mut finger = Finger::default();','let mut finger = Finger::default();\n    let trial=std::env::var_os("XSIM_CONTROLS_TRIAL").is_some();').replace('if let Some(packet) = finger.route(&mut menu(lease), &payload)','if let Some(packet) = (if trial {finger.route(&mut menu(lease), &payload)} else {Some(payload)})')
f.write_text(s)
