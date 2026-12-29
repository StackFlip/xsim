    fn gesture(finger:&mut Finger,menu:&mut Menu,phase:&str,x:f64,y:f64){
        assert_eq!(finger.route(menu,&touch(phase,x/360.0,y/780.0)),None);
    }

    #[test]
    fn starts_small_and_tolerates_tap_jitter() {
        let mut m=Menu::default();
        let mut f=Finger::default();
        assert!(!m.open);
        assert_eq!(m.center(),(254.0,23.0));
        gesture(&mut f,&mut m,"begin",240.0,29.0);
        gesture(&mut f,&mut m,"move",242.0,29.0);
        gesture(&mut f,&mut m,"end",243.0,30.0);
        assert!(m.open);
    }

    #[test]
    fn drag_follows_the_finger_docks_and_never_opens_or_touches_the_app() {
        let mut m=Menu::default();
        let mut f=Finger::default();
        gesture(&mut f,&mut m,"begin",259.0,23.0);
        gesture(&mut f,&mut m,"move",185.0,390.0);
        assert_eq!(m.center(),(180.0,390.0));
        gesture(&mut f,&mut m,"end",60.0,390.0);
        assert_eq!(m.center(),(21.0,390.0));
        assert!(!m.open);
        for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,21.0,390.0);}
        assert!(m.open);
        for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,28.0,60.0);}
        assert_eq!(m.center(),(21.0,390.0));
        assert!(!m.open);
        m.screen.2=1;
        assert_eq!(m.center(),(21.0,180.0));
        for phase in ["begin","end"] {gesture(&mut f,&mut m,phase,180.0,759.0);}
        assert!(m.open);
    }

    #[test]
    fn disconnected_drag_restores_dock_and_swipes_across_button_stay_in_app() {
        let mut m=Menu::default();
        let mut f=Finger::default();
        gesture(&mut f,&mut m,"begin",254.0,23.0);
        gesture(&mut f,&mut m,"move",181.0,380.0);
        f.cancel(&mut m);
        assert_eq!(m.center(),(254.0,23.0));
        for (phase,y) in [("begin",260.0),("move",30.0),("end",23.0)] {
            let packet=touch(phase,254.0/360.0,y/780.0);
            assert_eq!(f.route(&mut m,&packet),Some(packet));
        }
        assert!(!m.open);
    }
