    #[test]
    fn nine_tiles_match_their_button_or_orientation() {
        for (dy, names) in [
            (-68.0,["landscape_left","portrait","landscape_right"]),
            (16.0,["app_switcher","home","lock"]),
            (100.0,["volume_down","toggle_keyboard","volume_up"])
        ] {
            for (dx,name) in [-96.0,0.0,96.0].into_iter().zip(names) {
                let mut menu=Menu::default();
                let mut finger=Finger::default();
                let (x,y)=(0.5+dx/360.0,0.5+dy/780.0);
                assert_eq!(finger.route(&mut menu,&touch("begin",x,y)),None);
                let (tag,obj)=if dy<0.0 {(7,json!({"orientation":name}))}else{(4,json!({"button":name}))};
                let mut expected=vec![tag];
                expected.extend(obj.to_string().bytes());
                assert_eq!(finger.route(&mut menu,&touch("end",x,y)),Some(expected));
                assert!(!menu.open);
            }
        }
    }
