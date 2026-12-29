from pathlib import Path
g=Path('src/crates/xsim-cli/src/gateway')
p=g/'controls.rs'
s=p.read_text().replace('#[derive(Debug)]\npub(super) struct Menu {','''type Point=(f64,f64);
#[derive(Debug)]
enum Dock { Status, Left(f64),Right(f64),Top(f64),Bottom(f64) }
#[derive(Debug)]
pub(super) struct Menu {
    dock:Dock,
    dragging:Option<Point>,''')
s=s.replace('open: true,\n            screen:', 'open: false,\n            dock:Dock::Status,dragging:None,\n            screen:').replace('self.screen = (w, h, turn);','self.screen = (w, h, turn);\n            self.dragging=None;')
a=s.index('    pub(super) fn state(')
b=s.index('        if dx.abs()',a)
s=s[:a]+'''    fn size(&self)->Point {
        let (w,h,t)=self.screen;
        let scale=360.0/f64::from(w.min(h));
        let (w,h)=(f64::from(w)*scale,f64::from(h)*scale);
        if t%2==1 {(h,w)}else{(w,h)}
    }

    fn center(&self)->Point {
        let (w,h)=self.size();
        self.dragging.unwrap_or_else(||match self.dock {
            Dock::Status=>(w-106.0,23.0),
            Dock::Left(p)=>(21.0,(p*h).clamp(49.0,h-42.0)),
            Dock::Right(p)=>(w-21.0,(p*h).clamp(49.0,h-42.0)),
            Dock::Top(p)=>((p*w).clamp(100.0,w-100.0),23.0),
            Dock::Bottom(p)=>((p*w).clamp(24.0,w-24.0),h-24.0),
        })
    }

    fn set_pos(&mut self,(x,y):Point,end:bool) {
        let (w,h)=self.size();
        let (x,y)=(x.clamp(11.0,w-11.0),y.clamp(11.0,h-11.0));
        if end {
            self.dock=if x.min(w-x)<y.min(h-y) {
                if x<w/2.0 {Dock::Left(y/h)} else {Dock::Right(y/h)}
            } else if y<h/2.0 {Dock::Top(x/w)} else {Dock::Bottom(x/w)};
            self.dragging=None;
        } else {self.dragging=Some((x,y));}
        self.revision+=1;
    }

    pub(super) fn state(&self)->Vec<u8> {
        let (w,h)=self.size();
        let (x,y)=self.center();
        let mut packet=vec![u8::from(self.open),self.screen.2,u8::from(self.dragging.is_some())];
        packet.extend((x/w).to_be_bytes());
        packet.extend((y/h).to_be_bytes());
        packet
    }

    fn point(&self,x:f64,y:f64)->Point {
        let (w,h)=self.size();
        let (x,y)=match self.screen.2 {
            1=>(1.0-y,x),2=>(1.0-x,1.0-y),3=>(y,1.0-x),_=>(x,y)
        };
        (x*w,y*h)
    }

    fn hit(&self,(x,y):Point)->Option<&'static str> {
        if !self.open {
            let (cx,cy)=self.center();
            return (self.dragging.is_none() && (x-cx).abs()<=20.0 && (y-cy).abs()<=20.0).then_some("open")
        }
        let (w,h)=self.size();
        let (dx,dy)=(x-w/2.0,y-h/2.0);
'''+s[b:]
s=s.replace('    app: bool,','    app: bool,\n    start:Point,\n    origin:Point,').replace('impl Finger {','''impl Finger {
    pub(super) fn cancel(&mut self,menu:&mut Menu) {
        if self.target==Some(("open",menu.revision)) && menu.dragging.take().is_some() {
            menu.revision+=1;
        }
        self.target=None;
    }
    fn slide(&mut self,menu:&mut Menu,point:Point,end:bool)->bool {
        let (dx,dy)=(point.0-self.start.0,point.1-self.start.1);
        if menu.dragging.is_none() && dx.hypot(dy)<5.0 {return false}
        menu.set_pos((self.origin.0+dx,self.origin.1+dy),end);
        self.target=(!end).then_some(("open",menu.revision));
        true
    }''').replace('        let hit = menu.hit(x, y);','''        let point=menu.point(x,y);
        if phase==Phase::Begin { self.cancel(menu); }
        let hit=menu.hit(point);''').replace('            self.target = hit.map','''            self.start=point;
            self.origin=menu.center();
            if menu.dragging.is_some() {self.app=false;return None}
            self.target = hit.map''').replace('        if hit != Some(name) || menu.revision != revision {','''        if menu.revision!=revision {self.target=None;return None}
        if name=="open" && self.slide(menu,point,phase==Phase::End) {return None}
        if name!="open" && hit!=Some(name) {''')
p.write_text(s)
p=g/'stream.rs'
s=p.read_text().replace('last != Some(state)','last.as_ref() != Some(&state)').replace('&[u8::from(state.0), state.1]','&state')
s=s.replace('    menu(lease).update(screen);\n    while lease.active(Instant::now()) {','    menu(lease).update(screen);\n    let result=(|| {\n    while lease.active(Instant::now()) {').replace('    write_ws_frame(writer, WsOpcode::Close, &[])\n}', '    write_ws_frame(writer, WsOpcode::Close, &[])\n    })();\n    finger.cancel(&mut menu(lease));\n    result\n}')
p.write_text(s)
