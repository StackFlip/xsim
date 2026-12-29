    #[test]
    fn status_icon_stays_at_same_raw_location_and_tools_follow_viewer() {
        for turn in 0..4 {
            let mut m=Menu{screen:(360,780,turn),..Menu::default()};
            let mut f=Finger::default();
            for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,254.0,23.0);}
            assert!(m.open);
        }
        let mut m=Menu{open:true,..Menu::default()};
        let mut f=Finger::default();
        for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,248.0,258.0);}
        assert_eq!(m.tools.page,"tools");
        for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,84.0,322.0);}
        assert_eq!(m.tools.page,"url");
        for key in [4,5,42]{
            for phase in ["down","up"] {
                let mut p=vec![6];
                p.extend(json!({"type":phase,"usage":key}).to_string().bytes());
                assert!(f.route(&mut m,&p).is_none());
            }
        }
        assert_eq!(m.tools.value,"a");
    }
