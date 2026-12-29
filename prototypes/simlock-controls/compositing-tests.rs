#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_blend_keeps_padding_and_alpha() {
        let mut data=vec![20,40,50,255,7,7,7,7,10,10,10,255,6,6,6,6];
        let patch=Patch{x:0,y:0,width:1,rgba:vec![100,20,200,255,255,0,0,0]};
        patch.paint(&mut data,8,true);
        assert_eq!(data,[200,20,100,255,7,7,7,7,10,10,10,255,6,6,6,6]);
    }
    #[test]
    fn broken_header_rejected(){assert!(metadata(std::path::Path::new("fake"),&[0;64]).is_none());}
}
