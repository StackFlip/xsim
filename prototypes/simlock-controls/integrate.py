from pathlib import Path
g=Path("src/crates/xsim-cli/src/gateway")
def edit(f,old,new):
 p=g/(f+'.rs')
 s=p.read_text()
 assert old in s,old
 p.write_text(s.replace(old,new,1))
edit('mod','mod controls;', 'mod controls;\nmod toolbox;\nmod native;')
edit('mod','Ok(simulators) => Reply::ok(&catalog(&simulators)),','''Ok(mut simulators) => {
    self.leases.retain_free(&mut simulators);
    Reply::ok(&catalog(&simulators))
},''')
edit('lease','    pub(super) fn all(&self, now:', '''    pub(super) fn retain_free(&self, devices:&mut Vec<Simulator>){
        let active=self.all(Instant::now());
        let others=self.controls.as_ref().and_then(|controls|Agent::new("catalog").ok().map(|reader|controls.all(&reader))).unwrap_or_default();
        devices.retain(|d|!active.iter().any(|l|l.simulator.udid==d.udid) && !others.iter().any(|(udid,_,_)|*udid==d.udid));
    }
    pub(super) fn all(&self, now:''')
edit('simulators','    /// Start an HTTP request for H.264','    fn frames(&self,_udid:&str)->Option<PathBuf>{None}\n    /// Start an HTTP request for H.264')
edit('simulators','    fn video(&self, udid: &str) -> Result<UnixStream, String> {','''    fn frames(&self,udid:&str)->Option<PathBuf>{Some(self.socket(udid).ok()?.with_file_name("frames.shm"))}
    fn video(&self, udid: &str) -> Result<UnixStream, String> {''')
edit('controls','    dock: Dock,','    pub tools:super::toolbox::Tools,\n    dock: Dock,')
edit('controls','            dock: Dock::Status,','            tools:super::toolbox::Tools::default(),\n            dock: Dock::Status,')
edit('controls','        if t % 2 == 1', '        if self.open && t % 2 == 1')
edit('controls','        let (x, y) = match self.screen.2 {','        let (x, y) = match if self.open {self.screen.2} else {0} {')
edit('controls','assert_eq!(m.center(), (21.0, 180.0))','assert_eq!(m.center(), (21.0, 390.0))')
edit('controls','phase, 180.0, 759.0','phase, 21.0, 390.0')
edit('controls','    pub(super) fn state(&self) -> Vec<u8> {','''    pub fn draw(&self)->Value {
        let (w,h)=self.size();
        let (x,y)=self.center();
        json!({"opened":self.open,"turn":self.screen.2,"drag":self.dragging.is_some(),"x":x/w,"y":y/h,"tools":self.tools.drawing()})
    }
    pub fn version(&self)->u64{self.revision}
    pub fn finish(&mut self,name:&str,ok:bool){
        self.revision+=1;
        if ok {
            self.tools.change("tools");
            self.tools.notice=if name=="capture" {"Saved in ~/Pictures/xsim"} else {"Done"}.into();
        } else {
            self.tools.notice=match name {
                "url"=>"Check the URL and scheme","location"=>"Use latitude, longitude","launch"=>"Check the bundle ID",
                "relaunch"|"terminate-now"|"push"|"revoke"|"grant"|"reset"=>"Check the foreground app",
                _=>"Action unavailable"
            }.to_owned();
        }
    }
    pub(super) fn state(&self) -> Vec<u8> {''')
p=g/'controls.rs'
s=p.read_text()
a=s.index('        for (center, row) in [',s.index('    fn hit('))
b=s.index('            if (dy - center)',a)
s=s[:a]+'''        if dy< -110.0 && (34.0..=104.0).contains(&dx) {
            return Some(if self.tools.page.is_empty(){"tools"}else{"back"});
        }
        if self.tools.editing(){
            if (-48.0..96.0).contains(&dy) && (-145.0..145.0).contains(&dx){
                const KEYS:[&str;40]=['''+','.join(f'"key{i}"' for i in range(40))+'''];
                for (index,key) in KEYS.iter().enumerate(){
                    let x=f64::from(u32::try_from(index%10).ok()?)*29.0-145.0;
                    let y=f64::from(u32::try_from(index/10).ok()?)*36.0-48.0;
                    if (x..x+29.0).contains(&dx)&&(y..y+36.0).contains(&dy){return Some(key)}
                }
            }
            if (97.0..144.0).contains(&dy){
                return Some(if dx< -96.0{"shift"}else if dx< -46.0{"symbols"}else if dx<6.0{"space"}else if dx<58.0{"delete"}else {"submit"})
            }
            return Some("gap");
        }
        let buttons=self.tools.buttons();
        for (center,row) in [-68.0,16.0,100.0].into_iter().zip(buttons.chunks_exact(3)) {
'''+s[b:]
s=s.replace('return Some(action);','return Some(*action);')
s=s.replace('        let (&3, body) = packet.split_first()? else {','''        if matches!(packet.first(),Some(6|8)) && menu.open && menu.tools.editing(){
            menu.tools.keyboard(packet);menu.revision+=1;return None;
        }
        let (&3, body) = packet.split_first()? else {''')
s=s.replace('        menu.open = name == "open";','''        if name=="tools" || (!menu.tools.page.is_empty() && name!="close") {
            menu.tools.act(name);
            menu.revision+=1;
            return None
        }
        menu.tools.change("");
        menu.open = name == "open";''')
p.write_text(s)
edit('tests','("begin", 0.064, 0.135), ("move", 0.5, 0.8)','("begin", 0.705, 0.029), ("move", 0.2, 0.5)')
edit('tests','("end", 0.5, 0.95)','("end", 0.05, 0.5)')
edit('tests','("begin", 0.5, 0.973), ("end", 0.5, 0.973)','("begin", 0.058, 0.5), ("end", 0.058, 0.5)')
edit('stream','    let source = host\n        .video','''    if let Some(root)=std::env::var_os("XSIM_CONTROLS_TRIAL") && let Some(path)=host.frames(&lease.simulator.udid) {
        let screen=screen_packet(host,&lease.simulator.udid).map_err(io::Error::other)?;
        menu(lease).update(&screen);
        if super::native::stream(&path,std::path::Path::new(&root),lease,viewer)?{return Ok(())}
    }
    let source = host
        .video''')
edit('stream','struct Packager {','pub(super) struct Packager {')
edit('stream','    fn packets(&mut self,','    pub(super) fn packets(&mut self,')
edit('stream','                    if let Some(packet) = (if trial {\n                        finger.route(&mut menu(lease), &payload)\n                    } else {\n                        Some(payload)\n                    }) && let Some(action) = action(&packet)','''                    let packet=if trial {
                        let (packet,job)={
                            let mut m=menu(lease);
                            let packet=finger.route(&mut m,&payload);
                            (packet,m.tools.pending.take())
                        };
                        if let Some((name,arg))=job {
                            let _guard=lease.agent();
                            if lease.active(Instant::now()){
                                let result=super::toolbox::perform(host,udid,name,&arg);
                                menu(lease).finish(name,result.is_ok());
                            }
                        }
                        packet
                    }else{Some(payload)};
                    if let Some(packet)=packet && let Some(action) = action(&packet)''')
edit('toolbox','()    _+', '()     _+')
