    #[test]
    fn cache_is_bounded_and_never_reuses_private_input() {
        let mut cache=Cache::default();
        let m=metadata_for_test();
        let public=json!({"opened":true,"turn":0,"tools":{"page":"tools","text":"","notice":"","editing":false}});
        let private=json!({"opened":true,"turn":0,"tools":{"page":"url","text":"private","notice":"","editing":true}});
        assert!(key(&m,&private).is_none());
        let patch=Arc::new(Patch::new(0,0,1,vec![0,0,0,255],false));
        cache.store(key(&m,&public),Arc::clone(&patch));
        assert!(cache.get(key(&m,&public)).is_some());
        for turn in 0..4 {
            for page in ["size","more","tools","contrast"] {
                let mut other=public.clone();
                other["turn"]=json!(turn);
                other["tools"]["page"]=json!(page);
                cache.store(key(&m,&other),Arc::clone(&patch));
            }
        }
        assert!(cache.layers.len()<=8);
        assert!(cache.get(None).is_none());
    }
    fn metadata_for_test()->ShmSlotMeta{
        ShmSlotMeta{width:1170,height:2532,bytes_per_row:4864,pixel_format:XSIM_FRAME_BGRA,shm_path:"test".into(),shm_gen:1,seq:1,offset:64,payload_len:12315648,received_at:Instant::now()}
    }
    #[test]
    fn spans_keep_round_corners_and_mixed_alpha() {
        let mut pixels=vec![80;4*4*4];
        let p=Patch::new(1,1,2,vec![0,0,0,0,100,200,150,255,120,40,80,127,0,60,200,255],false);
        p.paint(&mut pixels,16,false);
        assert_eq!(&pixels[20..28],&[80,80,80,80,100,200,150,80]);
        assert_eq!(&pixels[36..44],&[100,60,80,80,0,60,200,80]);
    }
