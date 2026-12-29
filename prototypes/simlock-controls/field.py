from pathlib import Path
p=Path('src/crates/xsim-cli/src/gateway/native.rs')
s=p.read_text()
s=s.replace('fn key(m:', '''fn split_editor(draw:&mut Value)->Option<Value>{
    let turn=draw.get("turn")?.as_u64()?;
    let tools=draw.get_mut("tools")?;
    if !tools.get("editing")?.as_bool()? || !tools.get("notice")?.as_str()?.is_empty() {return None}
    let text=tools.get_mut("text")?;
    if text.as_str()?.is_empty(){return None}
    let input=std::mem::replace(text,json!(""));
    Some(json!({"turn":turn,"input":input}))
}
fn key(m:''')
s=s.replace('''        || tools.get("editing")?.as_bool()?
''','')
a=s.index('        || !matches!(\n            page,')
b=s.index('    Some(Key {',a)
s=s[:a]+'''    {return None}
    let id=if tools.get("editing")?.as_bool()? {
        if !matches!(page,"url"|"launch"|"location"|"clipboard"|"push"){return None}
        format!("{page}-{}-{}",tools.get("rows")?,tools.get("symbols").and_then(Value::as_bool).unwrap_or_default())
    }else if matches!(page,""|"tools"|"more"|"size"|"biometric"|"contrast"|"permission"|"confirm") {
        page.to_owned()
    }else{return None};
'''+s[b:]
s=s.replace("page: page.into(),","page: id,")
s=s.replace('for name in ["", "tools", "more"]', 'for name in ["", "tools", "more", "url"]')
s=s.replace('let (x, y, size) = (word()?, word()?, word()?);','let (x, y, size, rows) = (word()?, word()?, word()?,word()?);')
s=s.replace('if size == 0','if size == 0 || rows==0 || rows>4096').replace('y.checked_add(size)','y.checked_add(rows)').replace('to_usize(size * size * 4)?','to_usize(size * rows * 4)?')
s=s.replace('let mut patch = None;', 'let mut patch = None;\n    let mut field=None;')
s=s.replace('''            let draw = menu(lease).draw();
            patch = Some(cache.layer(&mut painter, &m, draw)?);''','''            let mut draw=menu(lease).draw();
            let text=split_editor(&mut draw);
            patch=Some(cache.layer(&mut painter,&m,draw)?);
            field=text.map(|t|painter.patch(&m,t)).transpose()?;''')
s=s.replace('''                layer.paint(dst, stride)
            }''','''                layer.paint(dst, stride);
            }
            if let Some(strip)=&field{strip.paint(dst,stride);}''')
s=s.replace('deadline = Instant::now() + Duration::from_millis(6);','''let now=Instant::now();
        deadline=now+if last.elapsed()<Duration::from_millis(250){Duration::from_millis(2)}else{Duration::from_millis(6)};''')
s=s.replace('deadline += Duration::from_millis(10);','deadline=now+Duration::from_micros(16_667);')
s=s.replace('''        let stride = usize::try_from(m.bytes_per_row)''','''        if menu(lease).version()!=version {continue}
        let Some(m)=latest(&file,path) else{continue};
        let stride = usize::try_from(m.bytes_per_row)''')
p.write_text(s)
p=Path('fast_paint.py')
s=p.read_text()
s=s.replace('def render(w,h,state):','''def input_strip(w,h,state):
    side=round(min(w,h)*312/360)
    scale=side/312
    x0,y0,x1,y1=[round(n*scale) for n in (16,56,296,90)]
    im=Image.new("RGBA",(x1-x0,y1-y0),"#303440")
    d=ImageDraw.Draw(im)
    face=font(round(14*scale))
    v=state["input"]+"│"
    if face.getlength(v)>268*scale:
        lo,hi=0,len(v)
        while lo<hi:
            mid=(lo+hi)//2
            if face.getlength('…'+v[mid:])>268*scale:lo=mid+1
            else:hi=mid
        v='…'+v[lo:]
    d.text((round(21*scale)-x0,round(72*scale)-y0),v,font=face,fill="#f5f7fc",anchor="lm")
    turn=state["turn"]
    x,y=[(x0,y0),(y0,side-x1),(side-x1,side-y1),(side-y1,x0)][turn]
    return spin(im,turn),((w-side)//2+x,(h-side)//2+y)

def render(w,h,state):
    if "input" in state:return input_strip(w,h,state)''')
s=s.replace("        if state['opened']:", "        if state.get('opened'):").replace("struct.pack('>III',x,y,im.width)","struct.pack('>IIII',x,y,im.width,im.height)").replace("current=(state['opened'],state['turn'])","current=(state.get('opened',True),state['turn'])")
p.write_text(s)
