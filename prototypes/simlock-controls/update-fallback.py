from pathlib import Path
g=Path('src/crates/xsim-cli/src/gateway')
p=g/'controls.rs'
s=p.read_text()
a=s.index('    pub(super) fn state(')
b=s.index('    fn point(',a)
p.write_text(s[:a]+s[b:])
p=g/'stream.rs'
s=p.read_text().replace('root.join("viewer.py")','root.join("fallback.py")').replace('''            let state = menu(lease).state();
            if last.as_ref() != Some(&state) {''','''            let state=menu(lease).version();
            if last!=Some(state){''').replace('push_packet(&mut packet, 4, &state)?;', 'push_packet(&mut packet, 4, &serde_json::to_vec(&menu(lease).draw())?)?;')
p.write_text(s)
s=Path('viewer.py').read_text().replace('from tile import panel','from paint import render as panel\nimport json').replace('panel(width,height,*state)','panel(width,height,state)').replace('state=struct.unpack(">BBBdd",body)','state=json.loads(body)').replace('opened,turn=state[:2]','opened,turn=state["opened"],state["turn"]').replace('    relay(sys.stdin.buffer','    print("Fallback video encoder",file=sys.stderr,flush=True)\n    relay(sys.stdin.buffer')
Path('fallback.py').write_text(s)
