    #[test]
    fn only_empty_editor_chrome_can_be_cached() {
        let m=metadata_for_test();
        let mut form=json!({"turn":1,"opened":true,"tools":{"editing":true,"page":"url","text":"private","notice":"","rows":["abcdef"]}});
        assert!(key(&m,&form).is_none());
        let field=split_editor(&mut form).expect("expected input strip");
        assert_eq!(field["input"],"private");
        assert!(!form.to_string().contains("private"));
        let a=key(&m,&form).expect("empty keyboard");
        form["tools"]["rows"]=json!(["ABCDEF"]);
        assert!(Some(a)!=key(&m,&form));
        form["tools"]["notice"]=json!("failure");
        assert!(key(&m,&form).is_none());
    }
