from pathlib import Path
g=Path("src/crates/xsim-cli/src/gateway")
p=g/"controls.rs"
s=p.read_text().replace('    revision: u64,','    revision: u64,\n    signal:std::sync::Arc<std::sync::Condvar>,').replace('            revision: 0,','            revision: 0,\n            signal:Default::default(),')
s=s.replace('self.revision += 1;','self.changed();').replace('menu.revision += 1;','menu.changed();')
s=s.replace('impl Menu {','''pub(super) fn wait_for_redraw(lease:&Lease,version:u64,delay:std::time::Duration){
    if delay.is_zero(){return}
    let m=menu(lease);
    if m.revision!=version{return}
    let signal=std::sync::Arc::clone(&m.signal);
    drop(signal.wait_timeout_while(m,delay,|s|s.revision==version).unwrap_or_else(std::sync::PoisonError::into_inner));
}
impl Menu {
    fn changed(&mut self){
        self.revision+=1;
        self.signal.notify_all();
    }
''')
p.write_text(s)
p=g/'native.rs'
s=p.read_text()
a=s.index('struct Patch {');b=s.index('struct Painter(')
s=s[:a]+Path('cached.rs').read_text()+s[b:]
a=s.index('        let patch = Patch {');b=s.index('        assert_eq!',a)
s=s[:a]+'''        let patch=Patch::new(0,0,1,vec![100,20,200,255,255,0,0,0],true);
        patch.paint(&mut data,8);
'''+s[b:]
s=s.replace('p.paint(&mut pixels,16,false);','p.paint(&mut pixels,16);').replace('100,200,150,80','100,200,150,255').replace('0,60,200,80','0,60,200,255')
s=s.replace('root.join("paint.py")','root.join("fast_paint.py")')
a=s.index('        Ok(Patch {');b=s.index('\n    }',a)
s=s[:a]+'''        Ok(Patch::new(to_usize(x)?,to_usize(y)?,to_usize(size)?,rgba,m.pixel_format==XSIM_FRAME_BGRA))'''+s[b:]
s=s.replace('''    if latest(&file, path).is_none() {
        return Ok(false);
    }''','''    let Some(first)=latest(&file,path) else {return Ok(false)};
    let mut cache=Cache::default();
    let turn=menu(lease).draw().get("turn").and_then(Value::as_u64).unwrap_or_default();
    let warm_layers=warm(root,first,turn);''')
s=s.replace('        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));','''        if let Some((_,version))=sent {
            super::controls::wait_for_redraw(lease,version,deadline.saturating_duration_since(Instant::now()));
        }
        for (key,layer) in warm_layers.try_iter(){cache.store(Some(key),layer);}''')
s=s.replace('patch = Some(painter.patch(&m, draw)?);','patch = Some(cache.layer(&mut painter,&m,draw)?);')
s=s.replace('layer.paint(dst, stride, m.pixel_format == XSIM_FRAME_BGRA)','layer.paint(dst,stride)')
p.write_text(s)
p=Path('paint.py')
s=p.read_text().replace("        sys.stdout.buffer.write(struct.pack", """        if state['opened']:
            im=im.copy()
            im.putalpha(im.getchannel('A').point([v if v<240 else 255 for v in range(256)]))
        sys.stdout.buffer.write(struct.pack""")
s=s.replace("print('Native layer',w,h,'open' if current[0] else 'closed','turn',current[1],file=sys.stderr,flush=True)","print('Rendered artwork',w,h,file=sys.stderr,flush=True)")
Path('fast_paint.py').write_text(s)
